use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use tao::event_loop::EventLoopProxy;
use tao::window::Window;
use url::Url;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

const MAX_TABS: usize = 24;
const ZOOM_FACTORS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
#[cfg(any(windows, target_os = "macos"))]
const MOBILE_USER_AGENT: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";

#[derive(Debug, Clone, Deserialize)]
pub struct BrowserBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRequest {
    pub workspace_id: String,
    pub session_id: String,
    pub action: String,
    pub tab_id: Option<String>,
    pub url: Option<String>,
    pub zoom: Option<f64>,
    pub mobile: Option<bool>,
    pub bounds: Option<BrowserBounds>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabState {
    pub id: String,
    pub url: String,
    pub title: String,
    pub loading: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub zoom: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserState {
    pub workspace_id: String,
    pub session_id: String,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_id: Option<String>,
    pub tabs: Vec<BrowserTabState>,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub enum BrowserShortcut {
    FocusAddress,
    Reload,
    CloseTab,
    NewTab,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Back,
    Forward,
}

pub struct TabEventOutcome {
    pub state: Option<BrowserState>,
    pub focus_owner: Option<(String, String)>,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum BrowserTabEvent {
    TitleChanged {
        tab_id: String,
        title: String,
    },
    LoadStarted {
        tab_id: String,
        url: String,
    },
    LoadFinished {
        tab_id: String,
        url: String,
    },
    UrlChanged {
        tab_id: String,
        url: String,
    },
    HistoryChanged {
        tab_id: String,
        can_go_back: bool,
        can_go_forward: bool,
    },
    NavigationCompleted {
        tab_id: String,
        success: bool,
        error: Option<String>,
        url: Option<String>,
        title: Option<String>,
        can_go_back: bool,
        can_go_forward: bool,
    },
    PopupRequested {
        parent_tab_id: String,
        url: String,
    },
    ZoomChanged {
        tab_id: String,
        zoom: f64,
    },
    Shortcut {
        tab_id: String,
        action: BrowserShortcut,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GroupKey {
    workspace_id: String,
    session_id: String,
}

struct GroupState {
    active_id: Option<String>,
    tab_order: Vec<String>,
}

struct PreviewTab {
    id: String,
    group: GroupKey,
    url: String,
    title: String,
    loading: bool,
    error: Option<String>,
    can_go_back: bool,
    can_go_forward: bool,
    zoom: f64,
    mobile: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    default_ua: Option<String>,
    webview: Option<WebView>,
}

fn is_bare_port_shorthand(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(':') else {
        return false;
    };
    let port_end = rest
        .find(|c: char| matches!(c, '/' | '?' | '#'))
        .unwrap_or(rest.len());
    let port = &rest[..port_end];
    !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
}

pub fn normalize_browser_url(raw: &str) -> Result<String, String> {
    if raw.len() > 8192 {
        return Err("浏览器地址过长".to_string());
    }
    let text = raw.trim();
    if text.is_empty() {
        return Err("浏览器地址不能为空".to_string());
    }
    let candidate = if is_bare_port_shorthand(text) {
        format!("http://localhost{text}")
    } else if is_local_host_without_scheme(text) {
        format!("http://{text}")
    } else if has_explicit_scheme(text) && !looks_like_host_port(text) {
        text.to_string()
    } else {
        format!("https://{text}")
    };
    let parsed = Url::parse(&candidate).map_err(|_| "浏览器地址格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅支持 http:// 或 https:// 网页地址".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("不允许在浏览器地址中携带账号密码".to_string());
    }
    Ok(parsed.to_string())
}

fn is_local_host_without_scheme(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("[::1]") {
        return rest.is_empty() || matches!(rest.as_bytes()[0], b':' | b'/' | b'?' | b'#');
    }
    let host_end = lower
        .find(|c: char| matches!(c, ':' | '/' | '?' | '#'))
        .unwrap_or(lower.len());
    let host = &lower[..host_end];
    if host == "localhost" || host == "0.0.0.0" {
        return true;
    }
    if host.ends_with(".local") && host.len() > 6 {
        return true;
    }
    let octets: Vec<u8> = host
        .split('.')
        .filter_map(|part| part.parse::<u8>().ok())
        .collect();
    if octets.len() == 4 && host.split('.').count() == 4 {
        let (a, b) = (octets[0], octets[1]);
        return a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b));
    }
    false
}

fn has_explicit_scheme(text: &str) -> bool {
    let Some(colon) = text.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &text[..colon];
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn looks_like_host_port(text: &str) -> bool {
    let Some(colon) = text.find(':') else {
        return false;
    };
    let host = &text[..colon];
    if !host.contains('.') || host.contains('/') || host.contains('?') || host.contains('#') {
        return false;
    }
    let rest = &text[colon + 1..];
    let port_end = rest
        .find(|c: char| matches!(c, '/' | '?' | '#'))
        .unwrap_or(rest.len());
    let port = &rest[..port_end];
    !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
}

fn is_valid_http_url(url: &str) -> bool {
    Url::parse(url)
        .map(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.username().is_empty()
                && u.password().is_none()
        })
        .unwrap_or(false)
}

fn make_rect(bounds: &BrowserBounds) -> Option<Rect> {
    if ![bounds.x, bounds.y, bounds.width, bounds.height]
        .iter()
        .all(|v| v.is_finite())
    {
        return None;
    }
    let x = bounds.x.max(0.0);
    let y = bounds.y.max(0.0);
    let width = bounds.width.max(0.0);
    let height = bounds.height.max(0.0);
    if width < 1.0 || height < 1.0 {
        return None;
    }
    Some(Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(width, height).into(),
    })
}

pub struct BrowserPreviewManager<E: 'static> {
    groups: HashMap<GroupKey, GroupState>,
    tabs: HashMap<String, PreviewTab>,
    visible_tab_id: Option<String>,
    last_bounds: Option<BrowserBounds>,
    revision: u64,
    next_tab_seq: u64,
    wrap_event: fn(BrowserTabEvent) -> E,
}

impl<E: 'static> BrowserPreviewManager<E> {
    pub fn new(wrap_event: fn(BrowserTabEvent) -> E) -> Self {
        Self {
            groups: HashMap::new(),
            tabs: HashMap::new(),
            visible_tab_id: None,
            last_bounds: None,
            revision: 0,
            next_tab_seq: 1,
            wrap_event,
        }
    }

    fn ensure_group(&mut self, key: &GroupKey) {
        self.groups.entry(key.clone()).or_insert_with(|| GroupState {
            active_id: None,
            tab_order: Vec::new(),
        });
    }

    pub fn snapshot(&mut self, workspace_id: &str, session_id: &str) -> BrowserState {
        let key = GroupKey {
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
        };
        self.ensure_group(&key);
        self.revision += 1;
        let group = self.groups.get(&key).expect("group just ensured");
        let tabs = group
            .tab_order
            .iter()
            .filter_map(|id| self.tabs.get(id))
            .map(|tab| BrowserTabState {
                id: tab.id.clone(),
                url: tab.url.clone(),
                title: tab.title.clone(),
                loading: tab.loading,
                error: tab.error.clone(),
                can_go_back: tab.can_go_back,
                can_go_forward: tab.can_go_forward,
                zoom: tab.zoom,
            })
            .collect();
        BrowserState {
            workspace_id: key.workspace_id,
            session_id: key.session_id,
            revision: self.revision,
            active_id: group.active_id.clone(),
            tabs,
        }
    }

    fn snapshot_group(&mut self, key: &GroupKey) -> BrowserState {
        self.snapshot(&key.workspace_id, &key.session_id)
    }

    pub fn hide_all(&mut self) {
        for tab in self.tabs.values() {
            if let Some(wv) = &tab.webview {
                let _ = wv.set_visible(false);
            }
        }
        self.visible_tab_id = None;
        self.last_bounds = None;
    }

    #[cfg(windows)]
    pub fn notify_parent_moved(&self) {
        use wry::WebViewExtWindows;
        if let Some(tab_id) = &self.visible_tab_id {
            if let Some(tab) = self.tabs.get(tab_id) {
                if let Some(wv) = &tab.webview {
                    unsafe {
                        let _ = wv.controller().NotifyParentWindowPositionChanged();
                    }
                }
            }
        }
    }

    #[cfg(not(windows))]
    pub fn notify_parent_moved(&self) {}

    pub fn handle_invoke<FExternal>(
        &mut self,
        window: &Window,
        preview_context: &mut WebContext,
        proxy: &EventLoopProxy<E>,
        req: BrowserRequest,
        open_external: FExternal,
    ) -> Result<BrowserState, String>
    where
        FExternal: Fn(&str),
    {
        if req.workspace_id.is_empty() || req.workspace_id.len() > 256 {
            return Err("无效的工作区标识".to_string());
        }
        if req.session_id.is_empty() || req.session_id.len() > 256 {
            return Err("无效的会话标识".to_string());
        }
        let key = GroupKey {
            workspace_id: req.workspace_id.clone(),
            session_id: req.session_id.clone(),
        };
        self.ensure_group(&key);

        match req.action.as_str() {
            "state" => Ok(self.snapshot_group(&key)),
            "hide" => {
                let should_hide = self
                    .visible_tab_id
                    .as_ref()
                    .and_then(|id| self.tabs.get(id))
                    .map(|tab| tab.group == key)
                    .unwrap_or(false);
                if should_hide {
                    self.hide_all();
                }
                Ok(self.snapshot_group(&key))
            }
            "open" => {
                let target_url = match req.url.as_deref().map(str::trim) {
                    Some(u) if !u.is_empty() => normalize_browser_url(u)?,
                    _ => String::new(),
                };
                let existing_id = if !target_url.is_empty() {
                    self.groups.get(&key).and_then(|g| {
                        g.tab_order.iter().find(|id| {
                            self.tabs
                                .get(*id)
                                .map(|t| t.url == target_url)
                                .unwrap_or(false)
                        })
                    }).cloned()
                } else {
                    None
                };

                if let Some(tab_id) = existing_id {
                    if let Some(g) = self.groups.get_mut(&key) {
                        g.active_id = Some(tab_id.clone());
                    }
                    let needs_reload = self
                        .tabs
                        .get(&tab_id)
                        .map(|t| t.error.is_some() || t.webview.is_none())
                        .unwrap_or(false);
                    if needs_reload {
                        self.load_tab_url(window, preview_context, proxy, &tab_id, &target_url)?;
                    }
                    return Ok(self.snapshot_group(&key));
                }

                let tab_id = self.create_tab(window, preview_context, proxy, &key, target_url)?;
                if let Some(g) = self.groups.get_mut(&key) {
                    g.active_id = Some(tab_id);
                }
                Ok(self.snapshot_group(&key))
            }
            "external" => {
                let tab_id = req
                    .tab_id
                    .clone()
                    .or_else(|| self.groups.get(&key).and_then(|g| g.active_id.clone()));
                let url_from_tab = tab_id.as_deref().and_then(|id| self.tabs.get(id)).and_then(|t| {
                    t.webview
                        .as_ref()
                        .and_then(|wv| wv.url().ok())
                        .filter(|u| is_valid_http_url(u))
                        .or_else(|| (!t.url.is_empty()).then(|| t.url.clone()))
                });
                let target = match url_from_tab.or(req.url) {
                    Some(raw) => normalize_browser_url(&raw)?,
                    None => return Err("当前没有可在外部浏览器打开的地址".to_string()),
                };
                open_external(&target);
                Ok(self.snapshot_group(&key))
            }
            _ => {
                let tab_id = req
                    .tab_id
                    .clone()
                    .or_else(|| self.groups.get(&key).and_then(|g| g.active_id.clone()))
                    .ok_or_else(|| "找不到对应的浏览器标签页".to_string())?;
                if self.tabs.get(&tab_id).map(|t| &t.group) != Some(&key) {
                    return Err("该浏览器标签页不属于当前会话".to_string());
                }

                match req.action.as_str() {
                    "activate" => {
                        if let Some(g) = self.groups.get_mut(&key) {
                            g.active_id = Some(tab_id);
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    "close" => {
                        self.close_tab(&tab_id);
                        Ok(self.snapshot_group(&key))
                    }
                    "navigate" => {
                        let raw = req.url.as_deref().unwrap_or("");
                        let target_url = normalize_browser_url(raw)?;
                        self.load_tab_url(window, preview_context, proxy, &tab_id, &target_url)?;
                        Ok(self.snapshot_group(&key))
                    }
                    "back" => {
                        self.go_back(&tab_id);
                        Ok(self.snapshot_group(&key))
                    }
                    "forward" => {
                        self.go_forward(&tab_id);
                        Ok(self.snapshot_group(&key))
                    }
                    "reload" => {
                        let url_to_load = self.tabs.get(&tab_id).and_then(|t| {
                            if t.webview.is_none() || t.error.is_some() {
                                (!t.url.is_empty()).then(|| t.url.clone())
                            } else {
                                None
                            }
                        });
                        if let Some(u) = url_to_load {
                            self.load_tab_url(window, preview_context, proxy, &tab_id, &u)?;
                        } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.error = None;
                            tab.loading = true;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.reload();
                            }
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    "stop" => {
                        self.stop_loading(&tab_id);
                        Ok(self.snapshot_group(&key))
                    }
                    "zoom" => {
                        let zoom = req.zoom.unwrap_or(1.0);
                        if !zoom.is_finite() || !(0.5..=2.0).contains(&zoom) {
                            return Err("无效的缩放比例".to_string());
                        }
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.zoom = zoom;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(zoom);
                            }
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    "mobile" => {
                        let mobile = req.mobile.unwrap_or(false);
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.mobile = mobile;
                            if let Some(wv) = &tab.webview {
                                apply_mobile_user_agent(wv, mobile, &mut tab.default_ua);
                            }
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    "devtools" => {
                        if let Some(tab) = self.tabs.get(&tab_id) {
                            if let Some(wv) = &tab.webview {
                                wv.open_devtools();
                            }
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    "bounds" => {
                        let is_active = self
                            .groups
                            .get(&key)
                            .and_then(|g| g.active_id.as_deref())
                            == Some(tab_id.as_str());
                        if !is_active {
                            return Ok(self.snapshot_group(&key));
                        }
                        let Some(bounds) = req.bounds else {
                            self.hide_all();
                            return Ok(self.snapshot_group(&key));
                        };
                        let Some(rect) = make_rect(&bounds) else {
                            self.hide_all();
                            return Ok(self.snapshot_group(&key));
                        };
                        let can_show = self
                            .tabs
                            .get(&tab_id)
                            .map(|t| !t.url.is_empty() && t.error.is_none())
                            .unwrap_or(false);
                        if !can_show {
                            self.hide_all();
                            return Ok(self.snapshot_group(&key));
                        }
                        if self.tabs.get(&tab_id).and_then(|t| t.webview.as_ref()).is_none() {
                            let url = self.tabs.get(&tab_id).map(|t| t.url.clone()).unwrap_or_default();
                            if !url.is_empty() {
                                self.load_tab_url(window, preview_context, proxy, &tab_id, &url)?;
                            }
                        }
                        for (other_id, other_tab) in &self.tabs {
                            if other_id != &tab_id {
                                if let Some(wv) = &other_tab.webview {
                                    let _ = wv.set_visible(false);
                                }
                            }
                        }
                        if let Some(tab) = self.tabs.get(&tab_id) {
                            if let Some(wv) = &tab.webview {
                                let _ = wv.set_bounds(rect);
                                let _ = wv.set_visible(true);
                                let current_zoom = current_webview_zoom(wv);
                                if current_zoom.map(|z| (z - tab.zoom).abs() > 0.005).unwrap_or(true) {
                                    let _ = wv.zoom(tab.zoom);
                                }
                                self.visible_tab_id = Some(tab_id);
                                self.last_bounds = Some(bounds);
                            }
                        }
                        Ok(self.snapshot_group(&key))
                    }
                    _ => Err("不支持的浏览器操作".to_string()),
                }
            }
        }
    }

    pub fn handle_tab_event(
        &mut self,
        window: &Window,
        preview_context: &mut WebContext,
        proxy: &EventLoopProxy<E>,
        event: BrowserTabEvent,
    ) -> TabEventOutcome {
        let none = || TabEventOutcome {
            state: None,
            focus_owner: None,
        };
        let state_only = |state: BrowserState| TabEventOutcome {
            state: Some(state),
            focus_owner: None,
        };
        match event {
            BrowserTabEvent::TitleChanged { tab_id, title } => {
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    if !title.trim().is_empty() {
                        tab.title = title;
                    }
                    tab.group.clone()
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::LoadStarted { tab_id, url } => {
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    tab.loading = true;
                    tab.error = None;
                    if is_valid_http_url(&url) {
                        tab.url = url;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(wv) = &tab.webview {
                        let (back, fwd) = macos_nav_state(wv);
                        tab.can_go_back = back;
                        tab.can_go_forward = fwd;
                    }
                    tab.group.clone()
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::LoadFinished { tab_id, url } => {
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    tab.loading = false;
                    if is_valid_http_url(&url) {
                        tab.url = url;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(wv) = &tab.webview {
                        let (back, fwd) = macos_nav_state(wv);
                        tab.can_go_back = back;
                        tab.can_go_forward = fwd;
                    }
                    tab.group.clone()
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::UrlChanged { tab_id, url } => {
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    if is_valid_http_url(&url) {
                        tab.url = url;
                    }
                    tab.group.clone()
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::HistoryChanged {
                tab_id,
                can_go_back,
                can_go_forward,
            } => {
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    tab.can_go_back = can_go_back;
                    tab.can_go_forward = can_go_forward;
                    tab.group.clone()
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::NavigationCompleted {
                tab_id,
                success,
                error,
                url,
                title,
                can_go_back,
                can_go_forward,
            } => {
                let mut hide_now = false;
                let Some(key) = self.tabs.get_mut(&tab_id).map(|tab| {
                    tab.loading = false;
                    tab.can_go_back = can_go_back;
                    tab.can_go_forward = can_go_forward;
                    if let Some(u) = url.filter(|u| is_valid_http_url(u)) {
                        tab.url = u;
                    }
                    if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
                        tab.title = t;
                    }
                    if success {
                        tab.error = None;
                    } else if let Some(msg) = error {
                        tab.error = Some(msg);
                        if self.visible_tab_id.as_deref() == Some(tab_id.as_str()) {
                            hide_now = true;
                        }
                    }
                    tab.group.clone()
                }) else {
                    return none();
                };
                if hide_now {
                    self.hide_all();
                }
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::PopupRequested { parent_tab_id, url } => {
                let Some(key) = self.tabs.get(&parent_tab_id).map(|t| t.group.clone()) else {
                    return none();
                };
                if self.tabs.len() >= MAX_TABS {
                    return none();
                }
                let Ok(normalized) = normalize_browser_url(&url) else {
                    return none();
                };
                if let Ok(new_tab_id) =
                    self.create_tab(window, preview_context, proxy, &key, normalized)
                {
                    if let Some(g) = self.groups.get_mut(&key) {
                        g.active_id = Some(new_tab_id);
                    }
                    return state_only(self.snapshot_group(&key));
                }
                none()
            }
            BrowserTabEvent::ZoomChanged { tab_id, zoom } => {
                if !zoom.is_finite() {
                    return none();
                }
                let rounded = (zoom.clamp(0.25, 5.0) * 1000.0).round() / 1000.0;
                let Some(key) = self.tabs.get_mut(&tab_id).and_then(|tab| {
                    if (tab.zoom - rounded).abs() <= 0.001 {
                        return None;
                    }
                    tab.zoom = rounded;
                    Some(tab.group.clone())
                }) else {
                    return none();
                };
                state_only(self.snapshot_group(&key))
            }
            BrowserTabEvent::Shortcut { tab_id, action } => {
                let Some(key) = self.tabs.get(&tab_id).map(|t| t.group.clone()) else {
                    return none();
                };
                match action {
                    BrowserShortcut::FocusAddress => TabEventOutcome {
                        state: None,
                        focus_owner: Some((key.workspace_id, key.session_id)),
                    },
                    BrowserShortcut::Reload => {
                        let url_to_load = self.tabs.get(&tab_id).and_then(|t| {
                            if t.webview.is_none() || t.error.is_some() {
                                (!t.url.is_empty()).then(|| t.url.clone())
                            } else {
                                None
                            }
                        });
                        if let Some(u) = url_to_load {
                            let _ = self.load_tab_url(window, preview_context, proxy, &tab_id, &u);
                        } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.error = None;
                            tab.loading = true;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.reload();
                            }
                        }
                        state_only(self.snapshot_group(&key))
                    }
                    BrowserShortcut::CloseTab => {
                        self.close_tab(&tab_id);
                        let empty = self
                            .groups
                            .get(&key)
                            .map(|g| g.tab_order.is_empty())
                            .unwrap_or(true);
                        let mut focus_owner = None;
                        if empty {
                            if let Ok(new_tab_id) =
                                self.create_tab(window, preview_context, proxy, &key, String::new())
                            {
                                if let Some(g) = self.groups.get_mut(&key) {
                                    g.active_id = Some(new_tab_id);
                                }
                                focus_owner = Some((key.workspace_id.clone(), key.session_id.clone()));
                            }
                        }
                        TabEventOutcome {
                            state: Some(self.snapshot_group(&key)),
                            focus_owner,
                        }
                    }
                    BrowserShortcut::NewTab => {
                        if let Ok(new_tab_id) =
                            self.create_tab(window, preview_context, proxy, &key, String::new())
                        {
                            if let Some(g) = self.groups.get_mut(&key) {
                                g.active_id = Some(new_tab_id);
                            }
                            self.hide_all();
                            return TabEventOutcome {
                                state: Some(self.snapshot_group(&key)),
                                focus_owner: Some((key.workspace_id, key.session_id)),
                            };
                        }
                        none()
                    }
                    BrowserShortcut::ZoomIn | BrowserShortcut::ZoomOut | BrowserShortcut::ZoomReset => {
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            let next = match action {
                                BrowserShortcut::ZoomReset => 1.0,
                                BrowserShortcut::ZoomIn => ZOOM_FACTORS
                                    .iter()
                                    .copied()
                                    .find(|&f| f > tab.zoom + 0.001)
                                    .unwrap_or(2.0),
                                BrowserShortcut::ZoomOut => ZOOM_FACTORS
                                    .iter()
                                    .rev()
                                    .copied()
                                    .find(|&f| f < tab.zoom - 0.001)
                                    .unwrap_or(0.5),
                                _ => tab.zoom,
                            };
                            tab.zoom = next;
                            if let Some(wv) = &tab.webview {
                                let _ = wv.zoom(next);
                            }
                        }
                        state_only(self.snapshot_group(&key))
                    }
                    BrowserShortcut::Back => {
                        self.go_back(&tab_id);
                        none()
                    }
                    BrowserShortcut::Forward => {
                        self.go_forward(&tab_id);
                        none()
                    }
                }
            }
        }
    }

    fn create_tab(
        &mut self,
        window: &Window,
        preview_context: &mut WebContext,
        proxy: &EventLoopProxy<E>,
        key: &GroupKey,
        url: String,
    ) -> Result<String, String> {
        if self.tabs.len() >= MAX_TABS {
            return Err("最多同时打开 24 个浏览器标签页，请先关闭部分标签页".to_string());
        }
        let tab_id = format!("tab_{}", self.next_tab_seq);
        self.next_tab_seq += 1;

        let webview = if !url.is_empty() {
            Some(self.build_child_webview(window, preview_context, proxy, &tab_id, &url)?)
        } else {
            None
        };
        let loading = !url.is_empty();
        let tab = PreviewTab {
            id: tab_id.clone(),
            group: key.clone(),
            url: url.clone(),
            title: url,
            loading,
            error: None,
            can_go_back: false,
            can_go_forward: false,
            zoom: 1.0,
            mobile: false,
            default_ua: None,
            webview,
        };
        self.tabs.insert(tab_id.clone(), tab);
        if let Some(g) = self.groups.get_mut(key) {
            g.tab_order.push(tab_id.clone());
        }
        Ok(tab_id)
    }

    fn load_tab_url(
        &mut self,
        window: &Window,
        preview_context: &mut WebContext,
        proxy: &EventLoopProxy<E>,
        tab_id: &str,
        url: &str,
    ) -> Result<(), String> {
        let has_webview = self
            .tabs
            .get(tab_id)
            .map(|t| t.webview.is_some())
            .unwrap_or(false);
        if !has_webview {
            let wv = self.build_child_webview(window, preview_context, proxy, tab_id, url)?;
            if let Some(tab) = self.tabs.get_mut(tab_id) {
                if tab.mobile {
                    apply_mobile_user_agent(&wv, true, &mut tab.default_ua);
                }
                tab.url = url.to_string();
                if tab.title.is_empty() {
                    tab.title = url.to_string();
                }
                tab.error = None;
                tab.loading = true;
                tab.webview = Some(wv);
            }
            return Ok(());
        }
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.url = url.to_string();
            tab.error = None;
            tab.loading = true;
            if let Some(wv) = &tab.webview {
                wv.load_url(url)
                    .map_err(|e| format!("无法加载页面：{e}"))?;
            }
        }
        Ok(())
    }

    fn close_tab(&mut self, tab_id: &str) {
        let Some(tab) = self.tabs.remove(tab_id) else {
            return;
        };
        if let Some(wv) = &tab.webview {
            let _ = wv.set_visible(false);
        }
        if self.visible_tab_id.as_deref() == Some(tab_id) {
            self.visible_tab_id = None;
            self.last_bounds = None;
        }
        if let Some(g) = self.groups.get_mut(&tab.group) {
            g.tab_order.retain(|id| id != tab_id);
            if g.active_id.as_deref() == Some(tab_id) {
                g.active_id = g.tab_order.last().cloned();
            }
        }
    }

    fn build_child_webview(
        &self,
        window: &Window,
        preview_context: &mut WebContext,
        proxy: &EventLoopProxy<E>,
        tab_id: &str,
        url: &str,
    ) -> Result<WebView, String> {
        let wrap = self.wrap_event;
        let initial_rect = self
            .last_bounds
            .as_ref()
            .and_then(make_rect)
            .unwrap_or_else(|| Rect {
                position: LogicalPosition::new(0.0, 0.0).into(),
                size: LogicalSize::new(480.0, 640.0).into(),
            });

        let proxy_title = proxy.clone();
        let tab_title = tab_id.to_string();
        let proxy_load = proxy.clone();
        let tab_load = tab_id.to_string();
        let proxy_popup = proxy.clone();
        let tab_popup = tab_id.to_string();

        let webview = WebViewBuilder::with_web_context(preview_context)
            .with_bounds(initial_rect)
            .with_visible(false)
            .with_devtools(true)
            .with_url(url)
            .with_document_title_changed_handler(move |title| {
                let _ = proxy_title.send_event(wrap(BrowserTabEvent::TitleChanged {
                    tab_id: tab_title.clone(),
                    title,
                }));
            })
            .with_on_page_load_handler(move |event, loaded_url| {
                let ev = match event {
                    PageLoadEvent::Started => BrowserTabEvent::LoadStarted {
                        tab_id: tab_load.clone(),
                        url: loaded_url,
                    },
                    PageLoadEvent::Finished => BrowserTabEvent::LoadFinished {
                        tab_id: tab_load.clone(),
                        url: loaded_url,
                    },
                };
                let _ = proxy_load.send_event(wrap(ev));
            })
            .with_navigation_handler(|target| {
                target == "about:blank" || is_valid_http_url(&target)
            })
            .with_new_window_req_handler(move |target| {
                if is_valid_http_url(&target) {
                    let _ = proxy_popup.send_event(wrap(BrowserTabEvent::PopupRequested {
                        parent_tab_id: tab_popup.clone(),
                        url: target,
                    }));
                }
                false
            })
            .build_as_child(window)
            .map_err(|e| format!("无法创建内置浏览器视图：{e}"))?;

        #[cfg(windows)]
        attach_windows_preview_handlers(&webview, tab_id, proxy, wrap);

        Ok(webview)
    }

    #[cfg(windows)]
    fn go_back(&self, tab_id: &str) {
        use wry::WebViewExtWindows;
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            unsafe {
                if let Ok(core) = wv.controller().CoreWebView2() {
                    let _ = core.GoBack();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn go_back(&self, tab_id: &str) {
        use wry::WebViewExtMacOS;
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            unsafe {
                let _ = wv.webview().goBack();
            }
        }
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    fn go_back(&self, tab_id: &str) {
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            let _ = wv.evaluate_script("history.back()");
        }
    }

    #[cfg(windows)]
    fn go_forward(&self, tab_id: &str) {
        use wry::WebViewExtWindows;
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            unsafe {
                if let Ok(core) = wv.controller().CoreWebView2() {
                    let _ = core.GoForward();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn go_forward(&self, tab_id: &str) {
        use wry::WebViewExtMacOS;
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            unsafe {
                let _ = wv.webview().goForward();
            }
        }
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    fn go_forward(&self, tab_id: &str) {
        if let Some(wv) = self.tabs.get(tab_id).and_then(|t| t.webview.as_ref()) {
            let _ = wv.evaluate_script("history.forward()");
        }
    }

    #[cfg(windows)]
    fn stop_loading(&mut self, tab_id: &str) {
        use wry::WebViewExtWindows;
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.loading = false;
            tab.error = None;
            if let Some(wv) = &tab.webview {
                unsafe {
                    if let Ok(core) = wv.controller().CoreWebView2() {
                        let _ = core.Stop();
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn stop_loading(&mut self, tab_id: &str) {
        use wry::WebViewExtMacOS;
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.loading = false;
            tab.error = None;
            if let Some(wv) = &tab.webview {
                unsafe {
                    wv.webview().stopLoading();
                }
            }
        }
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    fn stop_loading(&mut self, tab_id: &str) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.loading = false;
            tab.error = None;
            if let Some(wv) = &tab.webview {
                let _ = wv.evaluate_script("window.stop()");
            }
        }
    }
}

#[cfg(windows)]
fn format_web_error(
    status: webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_ERROR_STATUS,
) -> Option<String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED => None,
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT => {
            Some("无法连接到目标地址（本地服务可能尚未启动）".to_string())
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => {
            Some("无法解析域名，请检查网址或网络连接".to_string())
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => Some("页面连接超时，请稍后重试".to_string()),
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        | COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => {
            Some("网络连接已中断或服务不可达".to_string())
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED => {
            Some("网站安全证书校验未通过".to_string())
        }
        _ => Some(format!("页面加载失败（错误码 {}）", status.0)),
    }
}

#[cfg(windows)]
fn current_webview_zoom(webview: &WebView) -> Option<f64> {
    use wry::WebViewExtWindows;
    let mut factor = 1.0f64;
    unsafe {
        if webview.controller().ZoomFactor(&mut factor).is_ok() && factor.is_finite() {
            return Some(factor);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn macos_nav_state(webview: &WebView) -> (bool, bool) {
    use wry::WebViewExtMacOS;
    let wk = webview.webview();
    unsafe { (wk.canGoBack(), wk.canGoForward()) }
}

#[cfg(target_os = "macos")]
fn current_webview_zoom(webview: &WebView) -> Option<f64> {
    use wry::WebViewExtMacOS;
    let factor = unsafe { webview.webview().pageZoom() } as f64;
    factor.is_finite().then_some(factor)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn current_webview_zoom(_webview: &WebView) -> Option<f64> {
    None
}

#[cfg(windows)]
fn apply_mobile_user_agent(webview: &WebView, mobile: bool, default_ua: &mut Option<String>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings2;
    use webview2_com::take_pwstr;
    use windows_core::{Interface, HSTRING, PWSTR};
    use wry::WebViewExtWindows;

    unsafe {
        let Ok(core) = webview.controller().CoreWebView2() else {
            return;
        };
        let Ok(settings) = core.Settings() else {
            return;
        };
        let Ok(settings2) = settings.cast::<ICoreWebView2Settings2>() else {
            return;
        };
        if default_ua.is_none() {
            let mut cur = PWSTR::null();
            if settings2.UserAgent(&mut cur).is_ok() {
                let s = take_pwstr(cur);
                if !s.is_empty() {
                    *default_ua = Some(s);
                }
            }
        }
        let target = if mobile {
            MOBILE_USER_AGENT
        } else {
            default_ua.as_deref().unwrap_or("")
        };
        let h = HSTRING::from(target);
        let _ = settings2.SetUserAgent(&h);
    }
}

#[cfg(target_os = "macos")]
fn apply_mobile_user_agent(webview: &WebView, mobile: bool, _default_ua: &mut Option<String>) {
    use objc2_foundation::NSString;
    use wry::WebViewExtMacOS;

    let wk = webview.webview();
    unsafe {
        if mobile {
            let ua = NSString::from_str(MOBILE_USER_AGENT);
            wk.setCustomUserAgent(Some(&ua));
        } else {
            wk.setCustomUserAgent(None);
        }
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn apply_mobile_user_agent(_webview: &WebView, _mobile: bool, _default_ua: &mut Option<String>) {}

#[cfg(windows)]
fn attach_windows_preview_handlers<E: 'static>(
    webview: &WebView,
    tab_id: &str,
    proxy: &EventLoopProxy<E>,
    wrap: fn(BrowserTabEvent) -> E,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
        COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_PERMISSION_STATE_DENY,
        COREWEBVIEW2_WEB_ERROR_STATUS,
    };
    use webview2_com::{
        take_pwstr, AcceleratorKeyPressedEventHandler, HistoryChangedEventHandler,
        NavigationCompletedEventHandler, PermissionRequestedEventHandler,
        SourceChangedEventHandler, ZoomFactorChangedEventHandler,
    };
    use windows_core::{BOOL, PWSTR};
    use wry::WebViewExtWindows;

    #[link(name = "user32")]
    extern "system" {
        fn GetKeyState(n_virt_key: i32) -> i16;
    }

    let controller = webview.controller();
    unsafe {
        // Sync native Ctrl+wheel / Ctrl+± zoom back to React state so zoom never snaps back.
        let proxy_zoom = proxy.clone();
        let tab_zoom = tab_id.to_string();
        let mut zoom_token = 0i64;
        let _ = controller.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(ctrl) = sender {
                    let mut factor = 1.0f64;
                    if ctrl.ZoomFactor(&mut factor).is_ok() && factor.is_finite() {
                        let _ = proxy_zoom.send_event(wrap(BrowserTabEvent::ZoomChanged {
                            tab_id: tab_zoom.clone(),
                            zoom: factor,
                        }));
                    }
                }
                Ok(())
            })),
            &mut zoom_token,
        );

        // Route common browser keyboard shortcuts while focus is inside the preview page.
        let proxy_key = proxy.clone();
        let tab_key = tab_id.to_string();
        let mut key_token = 0i64;
        let _ = controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                if args.KeyEventKind(&mut kind).is_err() {
                    return Ok(());
                }
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                {
                    return Ok(());
                }
                let mut vk = 0u32;
                if args.VirtualKey(&mut vk).is_err() {
                    return Ok(());
                }
                let ctrl = GetKeyState(0x11) < 0;
                let alt = GetKeyState(0x12) < 0;
                let action = if ctrl && !alt {
                    match vk {
                        0x4C => Some(BrowserShortcut::FocusAddress), // Ctrl+L
                        0x52 => Some(BrowserShortcut::Reload),       // Ctrl+R
                        0x57 => Some(BrowserShortcut::CloseTab),     // Ctrl+W
                        0x54 => Some(BrowserShortcut::NewTab),       // Ctrl+T
                        0xBB | 0x6B => Some(BrowserShortcut::ZoomIn), // Ctrl+= / Ctrl++
                        0xBD | 0x6D => Some(BrowserShortcut::ZoomOut), // Ctrl+-
                        0x30 | 0x60 => Some(BrowserShortcut::ZoomReset), // Ctrl+0
                        _ => None,
                    }
                } else if !ctrl && !alt && vk == 0x74 {
                    Some(BrowserShortcut::Reload) // F5
                } else if alt && !ctrl {
                    match vk {
                        0x25 => Some(BrowserShortcut::Back),    // Alt+Left
                        0x27 => Some(BrowserShortcut::Forward), // Alt+Right
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(shortcut) = action {
                    let _ = args.SetHandled(true);
                    let _ = proxy_key.send_event(wrap(BrowserTabEvent::Shortcut {
                        tab_id: tab_key.clone(),
                        action: shortcut,
                    }));
                }
                Ok(())
            })),
            &mut key_token,
        );

        let Ok(core) = controller.CoreWebView2() else {
            return;
        };

        // Preview pages are sandboxed: deny privileged hardware/browser permissions by default.
        let mut perm_token = 0i64;
        let _ = core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                }
                Ok(())
            })),
            &mut perm_token,
        );

        let proxy_hist = proxy.clone();
        let tab_hist = tab_id.to_string();
        let mut hist_token = 0i64;
        let _ = core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let mut back = BOOL(0);
                    let mut fwd = BOOL(0);
                    let _ = wv.CanGoBack(&mut back);
                    let _ = wv.CanGoForward(&mut fwd);
                    let _ = proxy_hist.send_event(wrap(BrowserTabEvent::HistoryChanged {
                        tab_id: tab_hist.clone(),
                        can_go_back: back.as_bool(),
                        can_go_forward: fwd.as_bool(),
                    }));
                }
                Ok(())
            })),
            &mut hist_token,
        );

        let proxy_src = proxy.clone();
        let tab_src = tab_id.to_string();
        let mut src_token = 0i64;
        let _ = core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let mut uri = PWSTR::null();
                    if wv.Source(&mut uri).is_ok() {
                        let url = take_pwstr(uri);
                        let _ = proxy_src.send_event(wrap(BrowserTabEvent::UrlChanged {
                            tab_id: tab_src.clone(),
                            url,
                        }));
                    }
                }
                Ok(())
            })),
            &mut src_token,
        );

        let proxy_nav = proxy.clone();
        let tab_nav = tab_id.to_string();
        let mut nav_token = 0i64;
        let _ = core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                let (Some(wv), Some(args)) = (sender, args) else {
                    return Ok(());
                };
                let mut ok = BOOL(0);
                let _ = args.IsSuccess(&mut ok);
                let success = ok.as_bool();
                let error = if success {
                    None
                } else {
                    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    if args.WebErrorStatus(&mut status).is_ok() {
                        format_web_error(status)
                    } else {
                        Some("页面加载失败".to_string())
                    }
                };
                let mut uri = PWSTR::null();
                let url = if wv.Source(&mut uri).is_ok() {
                    Some(take_pwstr(uri))
                } else {
                    None
                };
                let mut title_pwstr = PWSTR::null();
                let title = if wv.DocumentTitle(&mut title_pwstr).is_ok() {
                    Some(take_pwstr(title_pwstr))
                } else {
                    None
                };
                let mut back = BOOL(0);
                let mut fwd = BOOL(0);
                let _ = wv.CanGoBack(&mut back);
                let _ = wv.CanGoForward(&mut fwd);
                let _ = proxy_nav.send_event(wrap(BrowserTabEvent::NavigationCompleted {
                    tab_id: tab_nav.clone(),
                    success,
                    error,
                    url,
                    title,
                    can_go_back: back.as_bool(),
                    can_go_forward: fwd.as_bool(),
                }));
                Ok(())
            })),
            &mut nav_token,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_browser_url;

    #[test]
    fn normalizes_local_and_web_urls() {
        assert_eq!(
            normalize_browser_url("http://127.0.0.1:8765/diagram-manager.html").unwrap(),
            "http://127.0.0.1:8765/diagram-manager.html"
        );
        assert_eq!(
            normalize_browser_url("localhost:3000").unwrap(),
            "http://localhost:3000/"
        );
        assert_eq!(
            normalize_browser_url("127.0.0.1:8765/a").unwrap(),
            "http://127.0.0.1:8765/a"
        );
        assert_eq!(
            normalize_browser_url("[::1]:5173").unwrap(),
            "http://[::1]:5173/"
        );
        assert_eq!(
            normalize_browser_url("example.com/docs").unwrap(),
            "https://example.com/docs"
        );
        assert_eq!(
            normalize_browser_url("dev.example.com:8443/app").unwrap(),
            "https://dev.example.com:8443/app"
        );
        assert_eq!(
            normalize_browser_url(":3000").unwrap(),
            "http://localhost:3000/"
        );
        assert_eq!(
            normalize_browser_url(":5173/app?a=1").unwrap(),
            "http://localhost:5173/app?a=1"
        );
        assert_eq!(
            normalize_browser_url("192.168.1.10:3000").unwrap(),
            "http://192.168.1.10:3000/"
        );
        assert_eq!(
            normalize_browser_url("10.0.0.5:8080/api").unwrap(),
            "http://10.0.0.5:8080/api"
        );
        assert_eq!(
            normalize_browser_url("172.16.0.2:5173").unwrap(),
            "http://172.16.0.2:5173/"
        );
        assert_eq!(
            normalize_browser_url("0.0.0.0:3000").unwrap(),
            "http://0.0.0.0:3000/"
        );
        assert_eq!(
            normalize_browser_url("mybox.local:3000").unwrap(),
            "http://mybox.local:3000/"
        );
    }

    #[test]
    fn rejects_unsafe_or_credential_urls() {
        assert!(normalize_browser_url("javascript:alert(1)").is_err());
        assert!(normalize_browser_url("file:///C:/Windows/win.ini").is_err());
        assert!(normalize_browser_url("http://user:pass@127.0.0.1:8765/").is_err());
        assert!(normalize_browser_url("   ").is_err());
    }
}
