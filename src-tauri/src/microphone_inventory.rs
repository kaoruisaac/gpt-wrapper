//! Trusted provider microphone inventory, per-tab capture configuration and
//! per-tab policy synchronization. Audio is handled by the provider page in
//! WebView2; device IDs are only ever used in the origin that produced them.
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, Webview};
use uuid::Uuid;

use super::{ensure_settings_webview, TabState};
use crate::audio_diagnostics as diagnostics;
use crate::general_settings::{GeneralSettingsState, MicrophoneBinding, PreferredMicrophone};
use crate::provider::Provider;

// Messages are trusted only from the HTTPS origin of the tab's own provider.
fn tab_source_trusted(app: &AppHandle, tab_id: usize, source: &str) -> bool {
    super::tab_provider(app, tab_id).is_some_and(|provider| provider.trusts_source(source))
}

fn provider_name(provider: Provider) -> &'static str {
    provider.default_title()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputDevice {
    pub device_id: String,
    pub group_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub devices: Vec<InputDevice>,
    pub status: &'static str,
    pub detail: String,
    pub can_request_access: bool,
    // Which provider origin produced these IDs, and how that provider
    // currently obtains the shared choice.
    pub provider: Provider,
    pub origin: String,
    pub binding: MicrophoneBinding,
    pub selected_device_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InventoryMessage {
    #[serde(rename = "kind")]
    _kind: String,
    request_id: String,
    #[serde(default)]
    devices: Vec<InputDevice>,
    #[serde(default)]
    error: Option<InventoryError>,
    counts: Option<InventoryCounts>,
    permission: Option<InventoryPermission>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InventoryCounts {
    raw: usize,
    missing_ids: usize,
    pseudo: usize,
    unnamed: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum InventoryPermission {
    Unknown,
    Granted,
    Denied,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
enum InventoryError {
    NotAllowedError,
    SecurityError,
    NotFoundError,
    NotReadableError,
    NotSupportedError,
    AbortError,
    UnknownError,
    Busy,
}

impl InventoryMessage {
    fn valid(&self, request_access: bool) -> bool {
        if self.error.is_some() {
            return self.devices.is_empty() && self.counts.is_none() && self.permission.is_none();
        }
        let (Some(counts), Some(permission)) = (&self.counts, self.permission) else {
            return false;
        };
        if (request_access && permission != InventoryPermission::Granted)
            || counts.raw > 128
            || counts.unnamed > counts.raw
            || counts.missing_ids > counts.raw
            || counts.pseudo > counts.raw
            || self.devices.len() > counts.raw
            || counts.raw != counts.missing_ids + counts.pseudo + self.devices.len()
        {
            return false;
        }
        let unnamed = self
            .devices
            .iter()
            .filter(|d| d.label.trim().is_empty())
            .count();
        if counts.unnamed < unnamed || counts.unnamed > unnamed + counts.missing_ids + counts.pseudo
        {
            return false;
        }
        let mut ids = HashSet::new();
        self.devices.iter().all(|d| {
            !d.device_id.is_empty()
                && !matches!(d.device_id.as_str(), "default" | "communications")
                && d.device_id.len() <= 1024
                && d.group_id.len() <= 1024
                && d.label.len() <= 512
                && ids.insert(&d.device_id)
        })
    }

    fn status(&self) -> &'static str {
        match self.error {
            Some(InventoryError::NotAllowedError | InventoryError::SecurityError) => "denied",
            Some(InventoryError::NotFoundError) => "noDevices",
            Some(InventoryError::NotSupportedError) => "unsupported",
            Some(InventoryError::NotReadableError) => "unreadable",
            Some(InventoryError::AbortError | InventoryError::UnknownError) => "unavailable",
            Some(InventoryError::Busy) => "busy",
            None if self.permission == Some(InventoryPermission::Denied) => "denied",
            None => {
                let counts = self.counts.as_ref().expect("validated inventory");
                let named = self
                    .devices
                    .iter()
                    .filter(|d| !d.label.trim().is_empty())
                    .count();
                let granted = self.permission == Some(InventoryPermission::Granted);
                if named > 0 && (granted || named == self.devices.len()) {
                    "ready"
                } else if granted {
                    "noSelectable"
                } else if counts.raw == 0 {
                    "empty"
                } else if counts.pseudo == counts.raw {
                    "pseudoOnly"
                } else {
                    "needsPermission"
                }
            }
        }
    }
}

type Reply = mpsc::Sender<Result<Inventory, String>>;
struct PendingInventory {
    tab: usize,
    origin: url::Origin,
    access: bool,
    sender: Reply,
    started: Instant,
}
pub struct InventoryBridge(Mutex<HashMap<String, PendingInventory>>);

// The epoch identifies the currently authorized choice. There is no global
// error lock: only acknowledgements and the latest per-tab attempt are shared.
pub struct MicrophoneRouting {
    epoch: AtomicUsize,
    acknowledged: Mutex<HashMap<usize, usize>>,
    latest_attempt: Mutex<HashMap<usize, String>>,
    // Tabs whose origin could not uniquely identify the shared choice, with
    // the page's reason. Only that tab's PTT is blocked.
    unresolved: Mutex<HashMap<usize, (usize, String)>>,
}
impl MicrophoneRouting {
    pub fn new() -> Self {
        Self {
            epoch: AtomicUsize::new(1),
            acknowledged: Mutex::new(HashMap::new()),
            latest_attempt: Mutex::new(HashMap::new()),
            unresolved: Mutex::new(HashMap::new()),
        }
    }
    fn reset_for_explicit_choice(&self) -> usize {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut ack) = self.acknowledged.lock() {
            ack.clear();
        }
        if let Ok(mut attempts) = self.latest_attempt.lock() {
            attempts.clear();
        }
        if let Ok(mut unresolved) = self.unresolved.lock() {
            unresolved.clear();
        }
        epoch
    }
    pub fn forget_tab(&self, tab_id: usize) {
        if let Ok(mut ack) = self.acknowledged.lock() {
            ack.remove(&tab_id);
        }
        if let Ok(mut attempts) = self.latest_attempt.lock() {
            attempts.remove(&tab_id);
        }
        if let Ok(mut unresolved) = self.unresolved.lock() {
            unresolved.remove(&tab_id);
        }
    }
    fn mark_ready(&self, tab_id: usize, epoch: usize) {
        if let Ok(mut ack) = self.acknowledged.lock() {
            ack.insert(tab_id, epoch);
        }
        if let Ok(mut unresolved) = self.unresolved.lock() {
            unresolved.remove(&tab_id);
        }
    }
    fn mark_unresolved(&self, tab_id: usize, epoch: usize, reason: &str) {
        if let Ok(mut ack) = self.acknowledged.lock() {
            ack.remove(&tab_id);
        }
        if let Ok(mut unresolved) = self.unresolved.lock() {
            unresolved.insert(tab_id, (epoch, reason.chars().take(32).collect()));
        }
    }
    fn unresolved_reason(&self, tab_id: usize, epoch: usize) -> Option<String> {
        self.unresolved
            .lock()
            .ok()?
            .get(&tab_id)
            .filter(|(at, _)| *at == epoch)
            .map(|(_, reason)| reason.clone())
    }
    fn remember_attempt(&self, tab_id: usize, attempt: String) {
        if !attempt.is_empty() && attempt.len() <= 64 {
            if let Ok(mut attempts) = self.latest_attempt.lock() {
                attempts.insert(tab_id, attempt);
            }
        }
    }
    fn take_failed_attempt(&self, tab_id: usize, attempt: &str) -> bool {
        if attempt.is_empty() {
            return false;
        }
        self.latest_attempt
            .lock()
            .map(|mut attempts| {
                if attempts.get(&tab_id).map(String::as_str) == Some(attempt) {
                    attempts.remove(&tab_id);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RouteMessage {
    kind: String,
    event: String,
    epoch: usize,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    attempt: String,
    #[serde(default)]
    purpose: String,
}

fn error_message(reason: &str) -> &'static str {
    match reason {
        "unavailable" => "選定麥克風目前無法使用，可重試或至 Settings 檢查。",
        "permission" => "網站的麥克風權限被拒絕，請檢查該平台的權限後重試。",
        "mismatch" => "實際音訊來源與選擇不同，已停止該次收音。",
        _ => "指定麥克風擷取失敗，下一次可直接重試。",
    }
}

fn unresolved_message(provider: Option<Provider>, reason: &str) -> String {
    let name = provider.map(provider_name).unwrap_or("此平台");
    let cause = match reason {
        "permission" => "尚未取得該網站的麥克風權限",
        "ambiguous" => "有多個同名裝置",
        _ => "清單中找不到同名裝置",
    };
    format!(
        "{name} 頁面無法辨識所選麥克風（{cause}）。請到 Settings → General，選擇 {name} 來源重新確認麥克風。"
    )
}

pub fn handle_route_message(app: &AppHandle, tab_id: usize, source: &str, raw: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let trusted = tab_source_trusted(app, tab_id, source);
    if trusted && crate::devices::runtime::route_message(app, tab_id, source, &value) {
        return true;
    }
    if value.get("kind").and_then(|kind| kind.as_str()) != Some("gpt-wrapper-microphone-route") {
        return false;
    }
    if !trusted {
        return true;
    }
    let Ok(message) = serde_json::from_value::<RouteMessage>(value) else {
        return true;
    };
    if message.kind != "gpt-wrapper-microphone-route" {
        return true;
    }
    let state = app.state::<MicrophoneRouting>();
    if state.epoch.load(Ordering::SeqCst) != message.epoch {
        return true;
    }
    match message.event.as_str() {
        "ready" => state.mark_ready(tab_id, message.epoch),
        "unresolved" => {
            state.mark_unresolved(tab_id, message.epoch, &message.reason);
            eprintln!(
                "[gpt-wrapper] microphone choice unresolved on tab {tab_id}: {}",
                message.reason
            );
        }
        "attempt" => {
            if message.purpose == "dictation" {
                state.remember_attempt(tab_id, message.attempt);
            } else if message.purpose == "voice" {
                // A new Voice gesture supersedes any previous Dictation
                // attempt in this tab; a delayed error cannot cancel PTT.
                if let Ok(mut attempts) = state.latest_attempt.lock() {
                    attempts.remove(&tab_id);
                }
            }
        }
        "error" => {
            let text = error_message(&message.reason);
            if message.purpose == "voice" {
                // Voice must never cancel a PTT hold or its pending Send,
                // including delayed Voice errors from the same tab.
                eprintln!("[gpt-wrapper] Voice microphone capture failed on tab {tab_id}: {text}");
                return true;
            }
            if message.purpose != "dictation" {
                return true;
            }
            // A delayed failure from a prior Dictation click must not cancel
            // a newer PTT session (or a PTT in a different tab).
            if !state.take_failed_attempt(tab_id, &message.attempt) {
                return true;
            }
            let tracker = &app.state::<super::PttState>().0;
            let cancelled_hold = tracker.current_generation(tab_id);
            tracker.clear_tab(tab_id);
            if let Some(tab) = super::get_tab_webview(app, tab_id) {
                let _ = tab.eval("window.__GPT_WRAPPER__?.cancelExplicitSend?.();");
                if let Some(generation) = cancelled_hold {
                    // Avoid stopping a newer session if this Stop is delayed.
                    super::trusted_click_guarded(
                        &tab,
                        super::DictationTarget::Finish {
                            allow_native_send: false,
                        },
                        Some(super::ClickGuard::Cancel(
                            std::sync::Arc::clone(tracker),
                            generation + 1,
                        )),
                    );
                }
            }
            eprintln!("[gpt-wrapper] Dictation microphone capture failed on tab {tab_id}: {text}");
        }
        "openSettings" => super::open_settings_window(app),
        "captureVerified" => {
            #[cfg(debug_assertions)]
            eprintln!("[gpt-wrapper] {} requested exact microphone and audio track ID verified on tab {tab_id}; actual isolated audio unverified", message.purpose);
        }
        _ => {}
    }
    true
}

pub fn sync_tab(app: &AppHandle, tab_id: usize, webview: &Webview) -> Result<(), String> {
    let Some(provider) = super::tab_provider(app, tab_id) else {
        return Ok(());
    };
    let url = webview.url().map_err(|e| e.to_string())?;
    if !provider.trusts_url(&url) {
        return Ok(());
    }
    let host = url.host_str().expect("trusted provider URL has a host");
    let settings = app.state::<GeneralSettingsState>();
    let routing = app.state::<MicrophoneRouting>();
    // Read a stable version: a concurrent selection must not pair old A
    // with new B's epoch and override the correct config in a new tab.
    // Each provider receives only an ID from its own origin (or a request to
    // match by name in that origin).
    let (selection, epoch) = loop {
        let before = routing.epoch.load(Ordering::SeqCst);
        let selection = settings.microphone_policy_at(provider, host)?;
        let after = routing.epoch.load(Ordering::SeqCst);
        if before == after {
            break (selection, after);
        }
    };
    let script = format!(
        "if (location.origin === {}) window.__GPT_WRAPPER_MIC_ROUTE__?.configure({}, {});",
        serde_json::to_string(&url.origin().ascii_serialization()).map_err(|e| e.to_string())?,
        serde_json::to_string(&selection).map_err(|e| e.to_string())?,
        epoch
    );
    webview.eval(&script).map_err(|e| e.to_string())
}

fn sync_all_tabs(app: &AppHandle) {
    let tab_ids = app
        .state::<TabState>()
        .lock()
        .map(|tabs| tabs.contexts.keys().copied().collect::<Vec<_>>())
        .unwrap_or_default();
    for tab_id in tab_ids {
        if let Some(tab) = super::get_tab_webview(app, tab_id) {
            if let Err(error) = sync_tab(app, tab_id, &tab) {
                eprintln!(
                    "[gpt-wrapper] failed to sync microphone preference on tab {tab_id}: {error}"
                );
            }
        }
    }
}

pub fn ptt_start_guard(app: &AppHandle, tab_id: usize) -> Result<(), String> {
    if let Some(ready) = crate::devices::runtime::route_ready(app, tab_id) {
        return if ready {
            Ok(())
        } else {
            Err("ESP32 route is not ready".into())
        };
    }
    let state = app.state::<MicrophoneRouting>();
    let epoch = state.epoch.load(Ordering::SeqCst);
    // Even Default must have received its policy before PTT clicks Start;
    // an unconfigured WebView cannot safely distinguish Default from B.
    let ready = state
        .acknowledged
        .lock()
        .map(|ack| ack.get(&tab_id) == Some(&epoch))
        .unwrap_or(false);
    if !ready {
        let unresolved = state.unresolved_reason(tab_id, epoch);
        // Re-sync: an unresolved origin match is retried (e.g. after the
        // user granted the site microphone permission).
        if let Some(tab) = super::get_tab_webview(app, tab_id) {
            let _ = sync_tab(app, tab_id, &tab);
        }
        if let Some(reason) = unresolved {
            return Err(unresolved_message(
                super::tab_provider(app, tab_id),
                &reason,
            ));
        }
        return Err("麥克風設定尚未同步至分頁，請再試一次。".into());
    }
    Ok(())
}

pub fn show_ptt_error(app: &AppHandle, tab_id: Option<usize>, reason: &str) {
    eprintln!("[gpt-wrapper] PTT blocked: {reason}");
    if let Some(tab_id) = tab_id {
        if let Some(tab) = super::get_tab_webview(app, tab_id) {
            let error_type = if reason.contains("尚未同步") {
                "pending"
            } else if reason == "inventory_permission_pending" {
                "busy"
            } else if reason.contains("無法辨識所選麥克風") {
                "confirm"
            } else {
                "unavailable"
            };
            let _ = tab.eval(&format!(
                "window.__GPT_WRAPPER_MIC_ROUTE__?.showError('{}');",
                error_type
            ));
        }
    }
    // Surface errors to the main window when the user is triggering tray-hidden PTT.
    if app
        .state::<super::TrayVisibilityState>()
        .tray_hidden
        .load(Ordering::SeqCst)
    {
        super::restore_main_window_from_tray(app);
    }
}

impl InventoryBridge {
    pub fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
    fn add(&self, id: String, request: PendingInventory) -> Result<(), String> {
        let mut pending = self.0.lock().map_err(|_| "inventory mutex poisoned")?;
        if request.access && pending.values().any(|p| p.access) {
            return Err("已有麥克風權限要求，請先完成或關閉該分頁後重試。".into());
        }
        pending.insert(id, request);
        Ok(())
    }
    fn remove(&self, id: &str) {
        if let Ok(mut pending) = self.0.lock() {
            pending.remove(id);
        }
    }
    pub fn forget_tab(&self, tab: usize) {
        if let Ok(mut pending) = self.0.lock() {
            pending.retain(|_, request| request.tab != tab);
        }
    }
    pub fn access_pending(&self) -> bool {
        self.0
            .lock()
            .map_or(true, |pending| pending.values().any(|p| p.access))
    }
    fn take(&self, id: &str, tab: usize, origin: &url::Origin) -> Option<PendingInventory> {
        let mut pending = self.0.lock().ok()?;
        pending
            .get(id)
            .filter(|p| p.tab == tab && &p.origin == origin)?;
        pending.remove(id)
    }
}

pub fn handle_message(app: &AppHandle, tab_id: usize, source: &str, raw: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    if value["kind"] != "gpt-wrapper-microphone-inventory" {
        return false;
    }
    let Some(provider) = super::tab_provider(app, tab_id) else {
        return true;
    };
    let Ok(url) = url::Url::parse(source) else {
        return true;
    };
    if !provider.trusts_url(&url) {
        return true;
    }
    let Ok(message) = serde_json::from_value::<InventoryMessage>(value) else {
        return true;
    };
    let origin = url.origin();
    let Some(request) = app
        .state::<InventoryBridge>()
        .take(&message.request_id, tab_id, &origin)
    else {
        return true;
    };
    if !message.valid(request.access) {
        let _ = request
            .sender
            .send(Err("麥克風清單回應無效，請重新整理。".into()));
        return true;
    }

    let name = provider_name(provider);
    let status = message.status();
    if diagnostics::enabled() {
        diagnostics::log(
            "inventory",
            serde_json::json!({
                "provider": provider.id(), "tab": tab_id, "elapsedMs": request.started.elapsed().as_millis(),
                "accessRequested": request.access, "status": status, "counts": message.counts,
                "filtered": message.devices.len(), "permission": message.permission, "error": message.error,
            }),
        );
    }
    let host = url.host_str().expect("trusted provider URL has a host");
    let settings = app.state::<GeneralSettingsState>();
    let binding = settings
        .microphone_binding_at(provider, host)
        .unwrap_or(MicrophoneBinding::NeedsConfirmation);
    let selected_device_id = match settings.microphone_policy_at(provider, host) {
        Ok(crate::general_settings::MicrophonePolicy::Device {
            device_id,
            resolve: false,
            ..
        }) => Some(device_id),
        _ => None,
    };
    let guidance = if cfg!(target_os = "macos") {
        "請確認網站權限與 macOS「系統設定 → 隱私權與安全性 → 麥克風」。"
    } else {
        "請確認網站與作業系統的麥克風權限。"
    };
    let detail = match status {
        "ready" => "已讀取可選用的音訊輸入裝置。".into(),
        "denied" => format!("{name} 麥克風權限遭拒。{guidance}確認後可重試。"),
        "empty" => format!("{name} 尚未列出音訊輸入。可先允許麥克風，再確認裝置是否已連接。"),
        "pseudoOnly" => "目前只有系統預設或通訊項目。允許麥克風後可重新列出可選的裝置。".into(),
        "needsPermission" => format!("{name} 隱藏了裝置名稱或識別資料。請先允許麥克風。"),
        "noSelectable" => "已取得麥克風權限，目前沒有可選裝置。請確認裝置連線後重新整理。".into(),
        "noDevices" => "系統找不到可用的音訊輸入。請確認裝置連線後重新整理。".into(),
        "unreadable" => "裝置目前無法讀取。請確認裝置連線、關閉占用裝置的程式，再重試。".into(),
        "unsupported" => "此分頁環境不支援麥克風存取或裝置列舉。".into(),
        "busy" => "請先完成權限確認，或等目前的 ESP32 聽寫結束再試。".into(),
        _ => "無法讀取麥克風清單。請重新整理或重試權限要求。".into(),
    };
    let _ = request.sender.send(Ok(Inventory {
        devices: message.devices,
        status,
        detail,
        can_request_access: matches!(
            status,
            "needsPermission"
                | "denied"
                | "empty"
                | "pseudoOnly"
                | "unreadable"
                | "unavailable"
                | "busy"
        ),
        provider,
        origin: origin.ascii_serialization(),
        binding,
        selected_device_id,
    }));
    true
}

// Only a loaded tab of the requested provider, on that provider's trusted
// origin, can answer for that provider. Another provider's list is never
// reported in its place.
fn trusted_inventory_webview(
    app: &AppHandle,
    provider: Provider,
) -> Result<(usize, Webview, url::Origin), String> {
    let tabs = app.state::<TabState>();
    let tabs = tabs.lock()?;
    let active = tabs.active_tab_id;
    let mut candidates = tabs
        .contexts
        .iter()
        .filter(|(tab_id, context)| {
            context.provider == provider && tabs.loaded_tabs.contains(tab_id)
        })
        .map(|(tab_id, _)| *tab_id)
        .collect::<Vec<_>>();
    candidates.sort_by_key(|tab_id| (*tab_id != active.unwrap_or(0), *tab_id));
    for tab_id in candidates {
        let Some(webview) = super::get_tab_webview(app, tab_id) else {
            continue;
        };
        if let Ok(url) = webview.url() {
            if provider.trusts_url(&url) {
                return Ok((tab_id, webview, url.origin()));
            }
        }
    }
    let name = provider_name(provider);
    Err(format!(
        "沒有可用的 {name} 頁面。請先開啟並載入 {name} 分頁。"
    ))
}

async fn query_inventory(
    app: AppHandle,
    provider: Provider,
    request_access: bool,
) -> Result<Inventory, String> {
    let (tab_id, webview, origin) = trusted_inventory_webview(&app, provider)?;
    let name = provider_name(provider);
    let request_id = Uuid::new_v4().to_string();
    let (sender, receiver) = mpsc::channel();
    let state = app.state::<InventoryBridge>();
    let encoded_origin =
        serde_json::to_string(&origin.ascii_serialization()).map_err(|e| e.to_string())?;
    let register = || {
        state.add(
            request_id.clone(),
            PendingInventory {
                tab: tab_id,
                origin,
                access: request_access,
                sender,
                started: Instant::now(),
            },
        )
    };
    if request_access && cfg!(target_os = "macos") {
        crate::devices::runtime::register_inventory_probe(&app, register)?;
    } else {
        register()?;
    }
    let method = if request_access {
        "requestAccess"
    } else {
        "query"
    };
    let encoded_id = serde_json::to_string(&request_id).map_err(|e| e.to_string())?;
    let token =
        serde_json::to_string(&crate::microphone_script_token()).map_err(|e| e.to_string())?;
    let script = format!(
        "if (location.origin === {encoded_origin}) window.__GPT_WRAPPER_MIC_INVENTORY__?.{method}({encoded_id}, {encoded_origin}, {token});"
    );
    if let Err(error) = webview.eval(&script) {
        state.remove(&request_id);
        return Err(format!("無法查詢 {name} 麥克風清單：{error}"));
    }
    let timeout = Duration::from_secs(if request_access { 60 } else { 5 });
    let result = tauri::async_runtime::spawn_blocking(move || receiver.recv_timeout(timeout))
        .await
        .map_err(|error| error.to_string())?;
    match result {
        Ok(result) => {
            if request_access
                && result
                    .as_ref()
                    .is_ok_and(|inventory| inventory.status == "ready")
            {
                // Same epoch only. Resolves an unresolved per-origin preference without
                // replacing a choice or stopping currently managed tracks.
                let routing = app.state::<MicrophoneRouting>();
                let epoch = routing.epoch.load(Ordering::SeqCst);
                if routing.unresolved_reason(tab_id, epoch).is_some() {
                    let _ = sync_tab(&app, tab_id, &webview);
                }
            }
            result
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if request_access {
                // Keep the reservation until the page confirms cleanup or navigates
                // away. A pending WebKit prompt cannot be aborted from JavaScript.
                let _ = webview.eval(&format!(
                    "if (location.origin === {encoded_origin}) window.__GPT_WRAPPER_MIC_INVENTORY__?.cancelAccess({encoded_id}, {token});"
                ));
            } else {
                state.remove(&request_id);
            }
            Err(format!(
                "{name} 音訊裝置查詢逾時，請完成權限確認或重新載入分頁後重試。"
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(format!("{name} 分頁已變更，請重新整理麥克風清單。"))
        }
    }
}

#[tauri::command]
pub async fn list_microphone_inputs(
    app: AppHandle,
    webview: Webview,
    provider: Option<Provider>,
    request_access: Option<bool>,
) -> Result<Inventory, String> {
    ensure_settings_webview(&webview)?;
    query_inventory(
        app,
        provider.unwrap_or_default(),
        request_access.unwrap_or(false),
    )
    .await
}

#[tauri::command]
pub fn get_preferred_microphone(
    app: AppHandle,
    webview: Webview,
) -> Result<PreferredMicrophone, String> {
    ensure_settings_webview(&webview)?;
    app.state::<GeneralSettingsState>().preferred_microphone()
}

// Validate the exact browser-origin identity before persisting; a label match
// alone does not authorize switching a device.
#[tauri::command]
pub async fn set_preferred_microphone(
    app: AppHandle,
    webview: Webview,
    preference: PreferredMicrophone,
    provider: Option<Provider>,
    origin: Option<String>,
) -> Result<PreferredMicrophone, String> {
    ensure_settings_webview(&webview)?;
    // The device ID is validated in the inventory of the provider it came from.
    let provider = provider.unwrap_or_default();
    let mut host = provider.hosts()[0].to_string();
    if let PreferredMicrophone::Device {
        device_id,
        label,
        group_id,
    } = &preference
    {
        let inventory = query_inventory(app.clone(), provider, false).await?;
        if origin
            .as_deref()
            .is_some_and(|expected| expected != inventory.origin)
            || inventory.status != "ready"
            || !inventory.devices.iter().any(|input| {
                input.device_id == *device_id
                    && input.label == *label
                    && input.group_id == *group_id
                    && !input.label.trim().is_empty()
            })
        {
            return Err("所選麥克風已變更或不可用，請重新整理音源清單後選取。".into());
        }
        host = url::Url::parse(&inventory.origin)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .ok_or("麥克風清單來源無效")?;
    }
    let saved = app
        .state::<GeneralSettingsState>()
        .set_microphone_for_origin(provider, &host, preference)?;
    app.state::<MicrophoneRouting>().reset_for_explicit_choice();
    sync_all_tabs(&app);
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_json_and_concrete_device_json_have_explicit_modes() {
        let default = serde_json::to_value(PreferredMicrophone::Default).unwrap();
        assert_eq!(default["mode"], "default");
        let selected = PreferredMicrophone::Device {
            device_id: "web-device".into(),
            label: "USB microphone".into(),
            group_id: "g".into(),
        };
        let value = serde_json::to_value(&selected).unwrap();
        assert_eq!(value["mode"], "device");
        assert_eq!(value["deviceId"], "web-device");
        assert_eq!(
            serde_json::from_value::<PreferredMicrophone>(value).unwrap(),
            selected
        );
    }
    #[test]
    fn preference_version_and_tab_attempts_are_isolated() {
        let route = MicrophoneRouting::new();
        let generation = route.epoch.load(Ordering::SeqCst);
        route.acknowledged.lock().unwrap().insert(2, generation);
        route.remember_attempt(2, "first".into());
        route.remember_attempt(3, "other".into());
        route.remember_attempt(2, "latest".into());
        assert!(
            !route.take_failed_attempt(2, "first"),
            "stale error cannot cancel a new click"
        );
        assert!(route.take_failed_attempt(2, "latest"));
        assert!(
            !route.take_failed_attempt(2, "latest"),
            "duplicate error is ignored"
        );
        assert_eq!(
            route
                .latest_attempt
                .lock()
                .unwrap()
                .get(&3)
                .map(String::as_str),
            Some("other")
        );
        route.mark_unresolved(2, generation, "ambiguous");
        assert_eq!(
            route.unresolved_reason(2, generation).as_deref(),
            Some("ambiguous")
        );
        assert_eq!(
            route.unresolved_reason(2, generation + 1),
            None,
            "stale epoch"
        );
        route.mark_ready(2, generation);
        assert_eq!(route.unresolved_reason(2, generation), None);
        route.mark_unresolved(2, generation, "missing");
        route.forget_tab(2);
        assert!(route.acknowledged.lock().unwrap().is_empty());
        assert_eq!(route.unresolved_reason(2, generation), None);
        assert_eq!(
            route
                .latest_attempt
                .lock()
                .unwrap()
                .get(&3)
                .map(String::as_str),
            Some("other")
        );
        let new_epoch = route.reset_for_explicit_choice();
        assert!(new_epoch > generation);
        assert!(route.acknowledged.lock().unwrap().is_empty());
        assert!(route.latest_attempt.lock().unwrap().is_empty());
    }

    #[test]
    fn unresolved_messages_name_the_provider_and_cause() {
        let text = unresolved_message(Some(Provider::Claude), "ambiguous");
        assert!(text.contains("Claude"));
        assert!(text.contains("多個同名裝置"));
        assert!(text.contains("無法辨識所選麥克風"));
        assert!(!unresolved_message(Some(Provider::Chatgpt), "permission").contains("Claude"));
    }

    #[test]
    fn inventory_status_distinguishes_hidden_empty_denied_and_unavailable() {
        for (raw, ids, pseudo, unnamed, devices, permission, status) in [
            (0, 0, 0, 0, "[]", "unknown", "empty"),
            (1, 0, 1, 0, "[]", "unknown", "pseudoOnly"),
            (1, 1, 0, 1, "[]", "unknown", "needsPermission"),
            (0, 0, 0, 0, "[]", "denied", "denied"),
            (1, 0, 1, 0, "[]", "granted", "noSelectable"),
            (0, 0, 0, 0, "[]", "granted", "noSelectable"),
            (
                1,
                0,
                0,
                1,
                r#"[{"deviceId":"hid","label":"","groupId":""}]"#,
                "unknown",
                "needsPermission",
            ),
            (
                2,
                0,
                0,
                1,
                r#"[{"deviceId":"hid","label":"","groupId":""},{"deviceId":"usb","label":"USB","groupId":"g"}]"#,
                "unknown",
                "needsPermission",
            ),
            (
                2,
                0,
                0,
                1,
                r#"[{"deviceId":"hid","label":"","groupId":""},{"deviceId":"usb","label":"USB","groupId":"g"}]"#,
                "granted",
                "ready",
            ),
            (
                2,
                0,
                0,
                0,
                r#"[{"deviceId":"usb-a","label":"USB","groupId":"g"},{"deviceId":"usb-b","label":"USB","groupId":"h"}]"#,
                "unknown",
                "ready",
            ),
        ] {
            let msg: InventoryMessage = serde_json::from_str(&format!(
                r#"{{"kind":"gpt-wrapper-microphone-inventory","requestId":"request","permission":"{permission}",
                     "counts":{{"raw":{raw},"missingIds":{ids},"pseudo":{pseudo},"unnamed":{unnamed}}},
                     "devices":{devices}}}"#
            )).unwrap();
            assert!(msg.valid(permission == "granted"));
            assert_eq!(msg.status(), status);
        }
        for (error, status) in [
            ("NotAllowedError", "denied"),
            ("NotFoundError", "noDevices"),
            ("NotReadableError", "unreadable"),
            ("NotSupportedError", "unsupported"),
            ("AbortError", "unavailable"),
            ("Busy", "busy"),
        ] {
            let msg: InventoryMessage = serde_json::from_value(serde_json::json!({
                "kind": "gpt-wrapper-microphone-inventory", "requestId": "request", "error": error,
            }))
            .unwrap();
            assert!(msg.valid(true));
            assert_eq!(msg.status(), status);
        }
    }

    #[test]
    fn inventory_validation_rejects_inconsistent_counts_and_ids() {
        let base = serde_json::json!({
            "kind": "gpt-wrapper-microphone-inventory", "requestId": "request", "permission": "unknown",
            "counts": {"raw": 2, "missingIds": 0, "pseudo": 0, "unnamed": 0},
            "devices": [
                {"deviceId": "one", "label": "Same device name", "groupId": "g1"},
                {"deviceId": "two", "label": "Same device name", "groupId": "g2"}
            ],
        });
        let valid = |value| {
            serde_json::from_value::<InventoryMessage>(value)
                .unwrap()
                .valid(false)
        };
        assert!(valid(base.clone()));
        assert!(!serde_json::from_value::<InventoryMessage>(base.clone())
            .unwrap()
            .valid(true));
        let mut forged = base.clone();
        forged["counts"]["raw"] = 1.into();
        assert!(!valid(forged));
        for id in ["", "default", "communications", "one"] {
            let mut forged = base.clone();
            forged["devices"][1]["deviceId"] = id.into();
            assert!(!valid(forged));
        }
    }

    #[test]
    fn inventory_pending_requests_are_tab_origin_and_request_scoped() {
        let bridge = InventoryBridge::new();
        let origin = url::Url::parse("https://chatgpt.com").unwrap().origin();
        let other = url::Url::parse("https://chat.openai.com").unwrap().origin();
        let request = |tab, access| PendingInventory {
            tab,
            origin: origin.clone(),
            access,
            sender: mpsc::channel().0,
            started: Instant::now(),
        };
        bridge.add("access".into(), request(1, true)).unwrap();
        assert!(bridge.access_pending());
        assert!(bridge.add("other probe".into(), request(2, true)).is_err());
        bridge.add("refresh".into(), request(2, false)).unwrap();
        assert!(bridge.take("access", 2, &origin).is_none());
        assert!(bridge.take("access", 1, &other).is_none());
        assert!(bridge.take("refresh", 2, &origin).is_some());
        assert!(bridge.take("refresh", 2, &origin).is_none());
        bridge.forget_tab(1);
        assert!(bridge.take("access", 1, &origin).is_none());
        assert!(!bridge.access_pending());
    }

    #[test]
    fn inventory_response_schema_rejects_extra_fields() {
        let data = r#"{"kind":"gpt-wrapper-microphone-inventory","requestId":"request","devices":[{"deviceId":"abc","groupId":"g","label":"USB"}]}"#;
        let parsed: InventoryMessage = serde_json::from_str(data).unwrap();
        assert_eq!(parsed.devices[0].label, "USB");
        assert!(serde_json::from_str::<InventoryMessage>(
            r#"{"kind":"gpt-wrapper-microphone-inventory","requestId":"a","unexpected":1}"#
        )
        .is_err());
    }
}
