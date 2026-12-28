use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use wuming_ai::official::{
    find_official_model, login_chatgpt_browser, login_chatgpt_device_code, login_claude,
    login_deepseek, login_grok, official_auth_from_credential, official_model_to_metadata,
    official_model_to_profile, official_models_for, official_provider_display_name,
    refresh_official_credential, revoke_deepseek, validate_authorize_url, AuthNotifyEvent,
    OfficialAuth,
};
use wuming_protocol::{
    is_official_provider, make_official_model_profile_id, parse_official_model_profile_id,
    ModelProfile, ProviderKind, OFFICIAL_PROVIDERS, OFFICIAL_PROVIDER_CHATGPT,
    OFFICIAL_PROVIDER_CLAUDE, OFFICIAL_PROVIDER_DEEPSEEK, OFFICIAL_PROVIDER_GROK,
};
use wuming_store::Store;

const LOGIN_TIMEOUT_MS: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone)]
struct PublicLoginState {
    id: String,
    status: String,
    expires_at: i64,
    authorize_url: Option<String>,
    user_code: Option<String>,
    manual_code: bool,
    error: Option<String>,
}

impl PublicLoginState {
    fn to_wire(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "status": self.status,
            "expiresAt": self.expires_at,
        });
        if let Some(ref url) = self.authorize_url {
            obj["authorizeUrl"] = json!(url);
        }
        if let Some(ref code) = self.user_code {
            obj["userCode"] = json!(code);
        }
        if self.manual_code {
            obj["manualCode"] = json!(true);
        }
        if let Some(ref err) = self.error {
            obj["error"] = json!(err);
        }
        obj
    }
}

struct ActiveLogin {
    public: PublicLoginState,
    cancel: CancellationToken,
    manual_tx: Option<oneshot::Sender<String>>,
    task: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct OfficialAccountManager {
    store: Store,
    logins: Arc<Mutex<HashMap<String, ActiveLogin>>>,
    op_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    refresh_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl OfficialAccountManager {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            logins: Arc::new(Mutex::new(HashMap::new())),
            op_locks: Arc::new(Mutex::new(HashMap::new())),
            refresh_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn op_lock(&self, provider: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.op_locks.lock().unwrap();
        map.entry(provider.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn refresh_lock(&self, provider: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.refresh_locks.lock().unwrap();
        map.entry(provider.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn accounts(&self) -> Vec<Value> {
        let logins = self.logins.lock().unwrap();
        OFFICIAL_PROVIDERS
            .iter()
            .map(|&provider| {
                let cred = self.store.get_official_credential(provider).ok().flatten();
                let logged_in = cred.is_some();
                let model_count = if logged_in {
                    official_models_for(provider).len()
                } else {
                    0
                };
                let mut item = json!({
                    "provider": provider,
                    "name": official_provider_display_name(provider),
                    "loggedIn": logged_in,
                    "modelCount": model_count,
                });
                if let Some(ref c) = cred {
                    if provider != OFFICIAL_PROVIDER_DEEPSEEK {
                        item["expiresAt"] = json!(c.expires_at);
                    }
                }
                if let Some(active) = logins.get(provider) {
                    item["login"] = active.public.to_wire();
                }
                item
            })
            .collect()
    }

    pub fn list_models_metadata(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for &provider in &OFFICIAL_PROVIDERS {
            let logged_in = self
                .store
                .get_official_credential(provider)
                .ok()
                .flatten()
                .is_some();
            if !logged_in {
                continue;
            }
            for spec in official_models_for(provider) {
                out.push(official_model_to_metadata(&spec));
            }
        }
        out
    }

    pub fn first_logged_in_model_profile(&self) -> Option<ModelProfile> {
        for &provider in &OFFICIAL_PROVIDERS {
            let logged_in = self
                .store
                .get_official_credential(provider)
                .ok()
                .flatten()
                .is_some();
            if !logged_in {
                continue;
            }
            if let Some(spec) = official_models_for(provider).into_iter().next() {
                return Some(official_model_to_profile(&spec));
            }
        }
        None
    }

    pub fn resolve_model_ref(&self, provider: &str, model_id: &str) -> Option<ModelProfile> {
        if !is_official_provider(provider) {
            return None;
        }
        let logged_in = self
            .store
            .get_official_credential(provider)
            .ok()
            .flatten()
            .is_some();
        if !logged_in {
            return None;
        }
        let spec = find_official_model(provider, model_id)?;
        Some(official_model_to_profile(&spec))
    }

    pub fn is_provider_logged_in(&self, provider: &str) -> bool {
        if !is_official_provider(provider) {
            return false;
        }
        self.store
            .get_official_credential(provider)
            .ok()
            .flatten()
            .is_some()
    }

    pub fn resolve_profile_by_id(&self, profile_id: &str) -> Option<ModelProfile> {
        let (provider, model_id) = parse_official_model_profile_id(profile_id)?;
        let spec = find_official_model(provider, model_id)?;
        Some(official_model_to_profile(&spec))
    }

    pub fn resolve_logged_in_profile_by_id(&self, profile_id: &str) -> Option<ModelProfile> {
        let (provider, model_id) = parse_official_model_profile_id(profile_id)?;
        if !self.is_provider_logged_in(provider) {
            return None;
        }
        let spec = find_official_model(provider, model_id)?;
        Some(official_model_to_profile(&spec))
    }

    pub async fn start(&self, provider: &str, method: &str) -> Result<(), String> {
        if !is_official_provider(provider) {
            return Err(format!("Unknown official provider: {provider}"));
        }
        let lock = self.op_lock(provider);
        let _guard = lock.lock().await;

        self.cancel_inner(provider).await;

        let login_id = Uuid::new_v4().to_string();
        let expires_at = Utc::now().timestamp_millis() + LOGIN_TIMEOUT_MS;
        let cancel = CancellationToken::new();
        let ready_notify = Arc::new(Notify::new());

        let (manual_tx, manual_rx) = if provider == OFFICIAL_PROVIDER_CLAUDE
            || (provider == OFFICIAL_PROVIDER_CHATGPT && method != "device_code")
        {
            let (tx, rx) = oneshot::channel::<String>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        {
            let mut logins = self.logins.lock().unwrap();
            logins.insert(
                provider.to_string(),
                ActiveLogin {
                    public: PublicLoginState {
                        id: login_id.clone(),
                        status: "pending".to_string(),
                        expires_at,
                        authorize_url: None,
                        user_code: None,
                        manual_code: false,
                        error: None,
                    },
                    cancel: cancel.clone(),
                    manual_tx,
                    task: None,
                },
            );
        }

        // Timeout watchdog (10 minutes)
        {
            let logins_timeout = self.logins.clone();
            let provider_timeout = provider.to_string();
            let login_id_timeout = login_id.clone();
            let cancel_timeout = cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_timeout.cancelled() => {}
                    _ = tokio::time::sleep(Duration::from_millis(LOGIN_TIMEOUT_MS as u64)) => {
                        let mut logins = logins_timeout.lock().unwrap();
                        if let Some(entry) = logins.get_mut(&provider_timeout) {
                            if entry.public.id == login_id_timeout && entry.public.status == "pending" {
                                entry.public.status = "error".to_string();
                                entry.public.error = Some("Authorization timed out. Please sign in again.".to_string());
                                entry.public.authorize_url = None;
                                entry.public.user_code = None;
                                entry.public.manual_code = false;
                                entry.manual_tx = None;
                            }
                        }
                        cancel_timeout.cancel();
                    }
                }
            });
        }

        // Spawn provider login background task
        let logins_bg = self.logins.clone();
        let store_bg = self.store.clone();
        let provider_bg = provider.to_string();
        let method_bg = method.to_string();
        let login_id_bg = login_id.clone();
        let cancel_bg = cancel.clone();
        let ready_bg = ready_notify.clone();

        let task = tokio::spawn(async move {
            let logins_notify = logins_bg.clone();
            let provider_notify = provider_bg.clone();
            let login_id_notify = login_id_bg.clone();
            let ready_notify_cb = ready_bg.clone();

            let notify = move |evt: AuthNotifyEvent| {
                let mut logins = logins_notify.lock().unwrap();
                if let Some(entry) = logins.get_mut(&provider_notify) {
                    if entry.public.id != login_id_notify || entry.public.status != "pending" {
                        return;
                    }
                    match evt {
                        AuthNotifyEvent::AuthUrl { url, manual_code } => {
                            if let Ok(valid) = validate_authorize_url(&provider_notify, &url) {
                                entry.public.authorize_url = Some(valid);
                                entry.public.manual_code = manual_code;
                            }
                        }
                        AuthNotifyEvent::DeviceCode {
                            verification_uri,
                            user_code,
                        } => {
                            if let Ok(valid) =
                                validate_authorize_url(&provider_notify, &verification_uri)
                            {
                                entry.public.authorize_url = Some(valid);
                                entry.public.user_code = Some(user_code);
                            }
                        }
                    }
                }
                ready_notify_cb.notify_waiters();
            };

            let outcome = match provider_bg.as_str() {
                OFFICIAL_PROVIDER_DEEPSEEK => login_deepseek(cancel_bg.clone(), notify).await,
                OFFICIAL_PROVIDER_CLAUDE => {
                    let rx = manual_rx.unwrap_or_else(|| oneshot::channel().1);
                    login_claude(cancel_bg.clone(), rx, notify).await
                }
                OFFICIAL_PROVIDER_CHATGPT => {
                    if method_bg == "device_code" {
                        login_chatgpt_device_code(cancel_bg.clone(), notify).await
                    } else {
                        let rx = manual_rx.unwrap_or_else(|| oneshot::channel().1);
                        login_chatgpt_browser(cancel_bg.clone(), rx, notify).await
                    }
                }
                OFFICIAL_PROVIDER_GROK => login_grok(cancel_bg.clone(), notify).await,
                _ => Err("Official account login is unavailable".to_string()),
            };

            match outcome {
                Ok(cred) if !cancel_bg.is_cancelled() => {
                    match store_bg.save_official_credential(&provider_bg, &cred) {
                        Ok(()) => {
                            // If no real custom chat models exist yet, switch demo sessions to this provider's first model.
                            let has_custom_chat = store_bg
                                .list_models()
                                .map(|ms| {
                                    ms.iter().any(|m| {
                                        m.provider != ProviderKind::Demo
                                            && store_bg.get_model_kind(&m.id) == "chat"
                                    })
                                })
                                .unwrap_or(false);
                            if !has_custom_chat {
                                if let Some(first_spec) =
                                    official_models_for(&provider_bg).into_iter().next()
                                {
                                    let profile_id = make_official_model_profile_id(
                                        &provider_bg,
                                        first_spec.id,
                                    );
                                    let _ = store_bg.migrate_demo_sessions_to_model(&profile_id);
                                    let _ = store_bg.migrate_orphaned_sessions_to_model(&profile_id);
                                }
                            }
                            let mut logins = logins_bg.lock().unwrap();
                            if let Some(entry) = logins.get_mut(&provider_bg) {
                                if entry.public.id == login_id_bg {
                                    entry.public.status = "complete".to_string();
                                    entry.public.authorize_url = None;
                                    entry.public.user_code = None;
                                    entry.public.manual_code = false;
                                    entry.public.error = None;
                                    entry.manual_tx = None;
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(provider = %provider_bg, error = %err, "failed to persist official credential");
                            let mut logins = logins_bg.lock().unwrap();
                            if let Some(entry) = logins.get_mut(&provider_bg) {
                                if entry.public.id == login_id_bg
                                    && entry.public.status == "pending"
                                {
                                    entry.public.status = "error".to_string();
                                    entry.public.error = Some(
                                        "Authorization failed. Check your network, account access and callback port, then sign in again."
                                            .to_string(),
                                    );
                                    entry.public.authorize_url = None;
                                    entry.public.user_code = None;
                                    entry.public.manual_code = false;
                                    entry.manual_tx = None;
                                }
                            }
                        }
                    }
                }
                Ok(_) => {
                    // Cancelled right as credential arrived; discard.
                }
                Err(err) => {
                    if !cancel_bg.is_cancelled() {
                        tracing::warn!(provider = %provider_bg, error = %err, "official account login failed");
                    }
                    let mut logins = logins_bg.lock().unwrap();
                    if let Some(entry) = logins.get_mut(&provider_bg) {
                        if entry.public.id == login_id_bg && entry.public.status == "pending" {
                            entry.public.status = "error".to_string();
                            entry.public.error = Some(if err.contains("timed out") {
                                "Authorization timed out. Please sign in again.".to_string()
                            } else {
                                "Authorization failed. Check your network, account access and callback port, then sign in again."
                                    .to_string()
                            });
                            entry.public.authorize_url = None;
                            entry.public.user_code = None;
                            entry.public.manual_code = false;
                            entry.manual_tx = None;
                        }
                    }
                }
            }
            cancel_bg.cancel();
            ready_bg.notify_waiters();
        });

        {
            let mut logins = self.logins.lock().unwrap();
            if let Some(entry) = logins.get_mut(provider) {
                if entry.public.id == login_id {
                    entry.task = Some(task);
                }
            }
        }

        // Wait briefly so fast auth_init / local OAuth URL generation returns authorizeUrl immediately
        // (frontend then calls window.open on the very first response without waiting for the 2s poll).
        let already_ready = {
            let logins = self.logins.lock().unwrap();
            logins
                .get(provider)
                .map(|e| e.public.authorize_url.is_some() || e.public.status != "pending")
                .unwrap_or(true)
        };
        if !already_ready {
            let _ = tokio::time::timeout(Duration::from_millis(1500), ready_notify.notified()).await;
        }

        Ok(())
    }

    pub fn submit(&self, provider: &str, login_id: &str, code: &str) -> Result<(), String> {
        let mut logins = self.logins.lock().unwrap();
        let Some(entry) = logins.get_mut(provider) else {
            return Err("Authorization session is no longer waiting for a callback".into());
        };
        if entry.public.id != login_id
            || entry.public.status != "pending"
            || entry.manual_tx.is_none()
        {
            return Err("Authorization session is no longer waiting for a callback".into());
        }
        let parsed = Url::parse(code.trim())
            .map_err(|_| "Paste the complete callback URL including code and state".to_string())?;
        let expected_state = entry
            .public
            .authorize_url
            .as_deref()
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "state")
                    .map(|(_, v)| v.into_owned())
            });
        let received_state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned());
        let received_code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .filter(|s| !s.is_empty());

        if expected_state.is_none() || received_state != expected_state || received_code.is_none() {
            return Err("Authorization callback state does not match".into());
        }

        entry.public.manual_code = false;
        if let Some(tx) = entry.manual_tx.take() {
            let _ = tx.send(parsed.to_string());
        }
        Ok(())
    }

    async fn cancel_inner(&self, provider: &str) {
        let handle = {
            let mut logins = self.logins.lock().unwrap();
            if let Some(entry) = logins.get_mut(provider) {
                if entry.public.status == "pending" {
                    entry.public.status = "cancelled".to_string();
                }
                entry.public.authorize_url = None;
                entry.public.user_code = None;
                entry.public.manual_code = false;
                entry.manual_tx = None;
                entry.cancel.cancel();
                entry.task.take()
            } else {
                None
            }
        };
        if let Some(h) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
    }

    pub async fn cancel(&self, provider: &str, login_id: &str) -> Result<(), String> {
        if !is_official_provider(provider) {
            return Err(format!("Unknown official provider: {provider}"));
        }
        let lock = self.op_lock(provider);
        let _guard = lock.lock().await;
        let matches = {
            let logins = self.logins.lock().unwrap();
            logins
                .get(provider)
                .map(|e| e.public.id == login_id)
                .unwrap_or(false)
        };
        if !matches {
            return Err("Authorization session is no longer active".into());
        }
        self.cancel_inner(provider).await;
        Ok(())
    }

    pub async fn logout(&self, provider: &str) -> Result<(), String> {
        if !is_official_provider(provider) {
            return Err(format!("Unknown official provider: {provider}"));
        }
        let lock = self.op_lock(provider);
        let _guard = lock.lock().await;
        self.cancel_inner(provider).await;

        let previous = if provider == OFFICIAL_PROVIDER_DEEPSEEK {
            self.store.get_official_credential(provider).ok().flatten()
        } else {
            None
        };
        self.store
            .delete_official_credential(provider)
            .map_err(|e| format!("Failed to delete official credential: {e}"))?;
        {
            let mut logins = self.logins.lock().unwrap();
            logins.remove(provider);
        }
        if let Some(prev) = previous {
            tokio::spawn(async move {
                revoke_deepseek(&prev.access).await;
            });
        }
        Ok(())
    }

    pub async fn resolve_auth(&self, provider: &str) -> Result<OfficialAuth, String> {
        let cred = self
            .store
            .get_official_credential(provider)
            .map_err(|e| format!("读取官方账号凭据失败：{e}"))?
            .ok_or_else(|| {
                format!(
                    "{} 官方直登账号未登录或已退出，请在「设置 -> 官方直登」中重新登录。",
                    official_provider_display_name(provider)
                )
            })?;

        if provider != OFFICIAL_PROVIDER_DEEPSEEK && Utc::now().timestamp_millis() >= cred.expires_at
        {
            return self.refresh_credential_locked(provider, &cred.access).await;
        }
        official_auth_from_credential(provider, &cred)
    }

    pub async fn force_refresh_auth(
        &self,
        provider: &str,
        failed_access: &str,
    ) -> Result<Option<OfficialAuth>, String> {
        if provider == OFFICIAL_PROVIDER_DEEPSEEK {
            return Ok(None);
        }
        self.refresh_credential_locked(provider, failed_access)
            .await
            .map(Some)
    }

    async fn refresh_credential_locked(
        &self,
        provider: &str,
        previous_access: &str,
    ) -> Result<OfficialAuth, String> {
        let lock = self.refresh_lock(provider);
        let _guard = lock.lock().await;

        let latest = self
            .store
            .get_official_credential(provider)
            .map_err(|e| format!("读取官方账号凭据失败：{e}"))?
            .ok_or_else(|| {
                format!(
                    "{} 官方直登账号已退出，请重新登录。",
                    official_provider_display_name(provider)
                )
            })?;
        // Another concurrent request may have already refreshed the token.
        if latest.access != previous_access && Utc::now().timestamp_millis() < latest.expires_at {
            return official_auth_from_credential(provider, &latest);
        }

        let refreshed = refresh_official_credential(provider, &latest).await.map_err(|_| {
            format!(
                "{} 授权已失效，请在「设置 -> 官方直登」中退出并重新登录。",
                official_provider_display_name(provider)
            )
        })?;
        self.store
            .save_official_credential(provider, &refreshed)
            .map_err(|e| format!("保存刷新后的授权凭据失败：{e}"))?;
        official_auth_from_credential(provider, &refreshed)
    }
}
