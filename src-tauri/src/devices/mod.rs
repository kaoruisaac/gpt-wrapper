mod audio;
mod audio_pipeline;
mod ble;
mod ble_frame;
mod control;
mod host;
mod ima_adpcm;
mod lifecycle;
#[cfg(target_os = "macos")]
#[path = "platform/macos/audio.rs"]
mod macos_audio;
pub mod runtime;
mod store;
mod transport;
#[cfg(windows)]
mod wifi;
#[cfg(target_os = "macos")]
#[path = "wifi_macos.rs"]
mod wifi;
mod wire;
#[cfg(windows)]
mod workstation;
#[cfg(target_os = "macos")]
#[path = "workstation_macos.rs"]
mod workstation;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use store::{PairState, Record, Store, Transport};
use tauri::{AppHandle, Manager, Webview};
use wire::*;
use zeroize::Zeroize;

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    revision: u64,
    receiver: String,
    audio: String,
    audio_bridge: crate::audio_bridge::AudioBridge,
    selected_id: Option<String>,
    devices: Vec<Value>,
    wizard: Option<Wizard>,
    error: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WizardStage {
    Search,
    Securing,
    Identify,
    Wifi,
    Transport,
    WaitingRuntime,
    Connecting,
    Discovering,
    Authenticating,
    Preparing,
    Committing,
    WaitingWifiOnly,
    Done,
    Canceling,
    Canceled,
    Error,
    RequiresReset,
}
impl WizardStage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Securing => "securing",
            Self::Identify => "identify",
            Self::Wifi => "wifi",
            Self::Transport => "transport",
            Self::WaitingRuntime => "waiting_runtime",
            Self::Connecting => "connecting",
            Self::Discovering => "discovering",
            Self::Authenticating => "authenticating",
            Self::Preparing => "preparing",
            Self::Committing => "committing",
            Self::WaitingWifiOnly => "waiting_wifi_only",
            Self::Done => "done",
            Self::Canceling => "canceling",
            Self::Canceled => "canceled",
            Self::Error => "error",
            Self::RequiresReset => "requires_reset",
        }
    }
}
impl From<&str> for WizardStage {
    fn from(s: &str) -> Self {
        match s {
            "search" => Self::Search,
            "securing" => Self::Securing,
            "identify" => Self::Identify,
            "wifi" => Self::Wifi,
            "transport" => Self::Transport,
            "waiting_runtime" => Self::WaitingRuntime,
            "connecting" => Self::Connecting,
            "discovering" => Self::Discovering,
            "authenticating" => Self::Authenticating,
            "preparing" => Self::Preparing,
            "committing" => Self::Committing,
            "waiting_wifi_only" => Self::WaitingWifiOnly,
            "done" => Self::Done,
            "canceling" => Self::Canceling,
            "canceled" => Self::Canceled,
            "error" => Self::Error,
            "requires_reset" => Self::RequiresReset,
            _ => unreachable!("unknown internal wizard stage"),
        }
    }
}
impl PartialEq<&str> for WizardStage {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceError {
    code: String,
    stage: String,
    reason: String,
    retry_action: String,
    needs_physical_reset: bool,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BleProgress {
    stage: transport::RuntimeStep,
    attempts: u32,
    elapsed_ms: u128,
    last_error: Option<String>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Wizard {
    id: String,
    revision: u64,
    target_id: Option<String>,
    stage: WizardStage,
    targets: Vec<ble::Target>,
    networks: Vec<Value>,
    ble_runtime: bool,
    ble_progress: Option<BleProgress>,
    transport: Transport,
    error: Option<DeviceError>,
    needs_physical_reset: bool,
}
pub struct Devices {
    engine: Arc<Mutex<Engine>>,
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    audio_worker: Mutex<Option<thread::JoinHandle<()>>>,
    pub(crate) host: Arc<Mutex<host::HostState>>,
    indicator: Arc<Mutex<crate::esp32_indicator::Cache>>,
}
struct Engine {
    store: Store,
    store_error: Option<String>,
    host: Arc<Mutex<host::HostState>>,
    wizard: Option<Wizard>,
    link: Option<ble::Link>,
    candidate: Option<Record>,
    revision: u64,
    stage_at: Instant,
    finalized: bool,
    finalize_nonces: Option<(String, String)>,
    pending_error: Option<DeviceError>,
}
/// UI/lifecycle eligibility only. Runtime control gates remain independent.
fn link_eligible(h: &host::HostState, r: &Record) -> bool {
    h.ready
        && h.evidence.get(&r.device).is_some_and(|p| {
            p.pair_id == r.pair_id
                && p.transport == r.transport
                && p.runtime_ready
                && matches!(p.phase.as_str(), "PAIRED" | "FINALIZED")
                && p.seen.elapsed() < Duration::from_secs(2)
        })
}

fn indicator_inputs(h: &host::HostState) -> (Option<String>, bool, bool, Option<&'static str>) {
    let selected = h.runtime.selected.clone();
    let record = selected.as_ref().and_then(|id| h.records.get(id));
    let online = record.is_some_and(|r| link_eligible(h, r));
    let audio = h.bridge.lock().is_ok_and(|b| b.ready());
    let transport = record.map(|r| match r.transport {
        Transport::Wifi => "wifi",
        Transport::Ble => "ble",
    });
    (selected, online, audio, transport)
}

#[tauri::command]
pub fn get_esp32_indicator_status(
    app: AppHandle,
    webview: Webview,
) -> Result<crate::esp32_indicator::Snapshot, String> {
    crate::ensure_host_webview(&webview)?;
    app.state::<Devices>()
        .indicator
        .lock()
        .map(|c| c.snapshot())
        .map_err(|_| "indicator_unavailable".into())
}

impl Devices {
    pub fn start(path: PathBuf, app: AppHandle) -> Result<Self, String> {
        let (store, store_error) = match Store::load(path.clone()) {
            Ok(s) => (s, None),
            Err(e) => (
                Store {
                    path,
                    data: Default::default(),
                },
                Some(e),
            ),
        };
        let host = Arc::new(Mutex::new(host::HostState::default()));
        host.lock().map_err(|_| "host_lock")?.records = store
            .data
            .pairs
            .iter()
            .map(|(id, r)| (id.clone(), r.clone()))
            .collect::<std::collections::HashMap<_, _>>()
            .into();
        let stop = Arc::new(AtomicBool::new(false));
        host.lock().map_err(|_| "host_lock")?.runtime.selected = store.data.selected.clone();
        let bridge = host.lock().map_err(|_| "host_lock")?.bridge.clone();
        workstation::start(stop.clone());
        #[cfg(windows)]
        audio::start(bridge, stop.clone());
        #[cfg(target_os = "macos")]
        let audio_worker = Mutex::new(Some(audio::start(bridge, stop.clone())));
        host::start(host.clone(), stop.clone(), app.clone());
        let indicator = Arc::new(Mutex::new(crate::esp32_indicator::Cache::default()));
        let notice_indicator = indicator.clone();
        let notice_host = host.clone();
        let notice_stop = stop.clone();
        thread::spawn(move || {
            let mut notices = lifecycle::Notices::default();
            let mut last_status = None;
            while !notice_stop.load(Ordering::SeqCst) {
                let mut display = (None, crate::esp32_indicator::Status::Unknown, None);
                let event = notice_host.lock().ok().and_then(|mut h| {
                    let (selected, online, audio, transport) = indicator_inputs(&h);
                    let interrupted = h.interruption.take().is_some_and(|id| Some(id) == selected);
                    display = (
                        selected.clone(),
                        crate::esp32_indicator::Status::current(selected.is_some(), online, audio),
                        transport,
                    );
                    let status = (selected.is_some(), online, audio);
                    if last_status != Some(status) {
                        // Fixed booleans only: no keys, SSIDs, audio or transcript.
                        eprintln!(
                            "[esp32-lifecycle] selected={} host_online={} audio_ready={}",
                            status.0, status.1, status.2
                        );
                        last_status = Some(status);
                    }
                    notices.update(selected, online, audio, interrupted, Instant::now())
                });
                // Release host/bridge/cache locks before targeted WebView I/O.
                let update = notice_indicator
                    .lock()
                    .ok()
                    .and_then(|mut c| c.update(display.0, display.1, display.2));
                if let Some(update) = update {
                    if let Some(host) = app.get_webview(crate::HOST_WEBVIEW_LABEL) {
                        let script = format!(
                            "window.__GPT_WRAPPER_TAB_HOST__?.indicator?.({});",
                            serde_json::to_string(&update).expect("indicator serialization")
                        );
                        if host.eval(&script).is_err() {
                            eprintln!("[esp32-indicator] host delivery failed");
                        }
                    }
                }
                if let Some(interrupted) = event {
                    if interrupted {
                        crate::tab_completion_notifications::device_notice(&app, interrupted);
                    }
                    // Temporarily disable the ESP32 offline notification (non-interrupted).
                    // if !interrupted {
                    //     crate::tab_completion_notifications::device_notice(&app, interrupted);
                    // }
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        let engine = Arc::new(Mutex::new(Engine {
            store,
            store_error,
            host: host.clone(),
            wizard: None,
            link: None,
            candidate: None,
            revision: 0,
            stage_at: Instant::now(),
            finalized: false,
            finalize_nonces: None,
            pending_error: None,
        }));
        let worker = engine.clone();
        let shutdown = stop.clone();
        thread::spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                if let Ok(_apartment) = ble::Apartment::enter() {
                    if let Ok(mut e) = worker.lock() {
                        if let Err(reason) = e.tick() {
                            e.fail(&reason);
                        }
                    }
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        Ok(Self {
            engine,
            stop,
            #[cfg(target_os = "macos")]
            audio_worker,
            host,
            indicator,
        })
    }
    pub fn stop(&self) {
        if let Ok(mut h) = self.host.lock() {
            h.runtime.invalidate += 1;
            h.runtime.cancelled = true;
            h.sessions.clear();
            runtime::close_bridge(&h.bridge);
        }
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        if let Some(worker) = self.audio_worker.lock().ok().and_then(|mut w| w.take()) {
            if worker.join().is_err() {
                eprintln!("[esp32-audio] output worker panicked during shutdown");
            }
        }
        if let Ok(mut e) = self.engine.try_lock() {
            e.link = None;
            e.host.lock().ok().map(|mut h| h.records_mut().clear());
        }
    }
}
impl Engine {
    // Bounded, local diagnostics; only fixed phase labels and internal error
    // codes, never request/response bodies, credentials, keys or nonces.
    fn pairing_log(&self, event: &str) {
        use std::io::Write;
        let path = self.store.path.with_file_name("esp32-pairing.log");
        let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() >= 128 * 1024);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!truncate)
            .truncate(truncate)
            .open(path)
        {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let _ = writeln!(f, "{seconds} {event}");
        }
        eprintln!("[esp32-pairing] {event}");
    }

    fn stage(&mut self, stage: &str) {
        if self.wizard.as_ref().is_some_and(|w| w.stage != stage) {
            self.pairing_log(&format!("stage={stage}"));
        }
        if let Some(w) = &mut self.wizard {
            if w.stage != stage {
                w.stage = stage.into();
                w.error = None;
                self.revision += 1;
                w.revision = self.revision;
                self.stage_at = Instant::now();
            }
        }
    }
    fn fail(&mut self, reason: &str) {
        let failure_stage = self
            .wizard
            .as_ref()
            .map(|w| w.stage.as_str())
            .unwrap_or("receiver")
            .to_owned();
        // Do not log arbitrary error strings, which may come from other layers.
        self.pairing_log(&format!(
            "failure stage={failure_stage} reset_required={}",
            reason.ends_with("_reset_required")
        ));
        let uncertain = reason.ends_with("_reset_required")
            || self.wizard.as_ref().is_some_and(|w| w.needs_physical_reset)
            || self.candidate.as_ref().is_some_and(|r| {
                matches!(r.state, PairState::CommittedWaitFinal | PairState::Paired)
            })
            || self.finalized;
        if let Some(c) = self.candidate.as_mut() {
            c.state = PairState::Quarantined;
            let mut next = self.store.data.clone();
            if next.candidates.contains_key(&c.device) {
                next.candidates.insert(c.device.clone(), c.clone());
                let _ = self.store.save(next);
            }
        }
        let history = self.host.lock().ok().and_then(|mut h| {
            let c = self.candidate.as_ref()?;
            h.records_mut().remove(&c.device);
            h.evidence.remove(&c.device);
            if let Some(worker) = &h.ble_discovery_worker {
                worker.unpark();
            }
            h.ble_pairing
                .as_ref()
                .filter(|p| p.device == c.device)
                .map(|p| p.history())
        });
        if let Some(history) = history {
            self.pairing_log(&format!("ble_runtime_history {history}"));
        }
        self.stage(if uncertain { "requires_reset" } else { "error" });
        if let Some(w) = &mut self.wizard {
            w.needs_physical_reset = uncertain
                || (self.candidate.is_some() && !self.link.as_ref().is_some_and(|l| l.usable()));
            let mut error = self.pending_error.take().unwrap_or_else(|| DeviceError {
                code: if reason.starts_with("E08_") {
                    "E08"
                } else if reason.starts_with("E09_") {
                    "E09"
                } else if reason.starts_with("E12_") {
                    "E12"
                } else if reason.starts_with("E21_") {
                    "E21"
                } else if reason.starts_with("ble_") || reason.starts_with("security_") {
                    "E06"
                } else {
                    "HostError"
                }
                .into(),
                stage: failure_stage,
                reason: reason.into(),
                retry_action: "retry".into(),
                needs_physical_reset: false,
            });
            error.needs_physical_reset = w.needs_physical_reset;
            error.retry_action = if w.needs_physical_reset {
                "physical_reset"
            } else {
                match error.code.as_str() {
                    "E08" => "wifi_entry",
                    "E09" => "rediscover",
                    "E12" => "new_session",
                    "E07" => "identify",
                    _ => "retry",
                }
            }
            .into();
            w.error = Some(error);
        }
    }
    fn snapshot(&self) -> Snapshot {
        let h = self.host.lock().ok();
        // Read raw and structured state under the same bridge lock.
        let (audio, audio_bridge) = h
            .as_ref()
            .and_then(|h| {
                h.bridge.lock().ok().map(|b| {
                    (
                        b.status.clone(),
                        crate::audio_bridge::AudioBridge::current(&b.status, b.ready(), b.recheck),
                    )
                })
            })
            .unwrap_or_else(|| {
                (
                    "Unavailable: worker_failed".into(),
                    crate::audio_bridge::AudioBridge::current(
                        "Unavailable: worker_failed",
                        false,
                        false,
                    ),
                )
            });
        let mut devices = Vec::new();
        for r in self.store.data.pairs.values() {
            let online = h.as_ref().is_some_and(|h| link_eligible(h, r));
            devices.push(json!({"id":r.device,"name":r.name,"ssid":r.ssid,"transport":r.transport,"gatt":h.as_ref().and_then(|h|h.ble_status.get(&r.device)),"pair":"Paired","selected":self.store.data.selected.as_ref()==Some(&r.device),"hostAuth":online,"error":h.as_ref().and_then(|h|if self.store.data.selected.as_ref()==Some(&r.device){h.runtime.route_error.clone()}else{None}),"link":if online{"Online"}else{"Offline"}}));
        }
        for r in self
            .store
            .data
            .candidates
            .values()
            .filter(|r| !self.store.data.pairs.contains_key(&r.device))
        {
            devices.push(json!({"id":r.device,"name":r.name,"ssid":r.ssid,"transport":r.transport,"gatt":h.as_ref().and_then(|h|h.ble_status.get(&r.device)),"pair":"Quarantined","selected":false,"hostAuth":false,"link":"Offline"}));
        }
        Snapshot {
            revision: self.revision,
            receiver: if h.as_ref().is_some_and(|h| h.ready) {
                "Ready".into()
            } else {
                h.as_ref()
                    .and_then(|h| h.error.clone())
                    .unwrap_or("Starting".into())
            },
            audio,
            audio_bridge,
            selected_id: self.store.data.selected.clone(),
            devices,
            wizard: self.wizard.clone().map(|mut wizard| {
                if matches!(wizard.stage.as_str(), "waiting_runtime" | "requires_reset") {
                    if let Some(p) = h.as_ref().and_then(|h| h.ble_pairing.as_ref()).filter(|p| {
                        self.candidate
                            .as_ref()
                            .is_some_and(|c| c.device == p.device)
                    }) {
                        wizard.ble_progress = Some(BleProgress {
                            stage: p.reached,
                            attempts: p.attempts,
                            elapsed_ms: p
                                .began
                                .elapsed()
                                .as_millis()
                                .min(transport::BLE_PAIRING_WINDOW.as_millis()),
                            last_error: p.last_error.clone(),
                        });
                    }
                }
                wizard
            }),
            error: self
                .store_error
                .clone()
                .or_else(|| {
                    h.as_ref().and_then(|h| {
                        h.wifi_error
                            .clone()
                            .map(|e| format!("Wi-Fi receiver: {e}"))
                            .or_else(|| h.ble_error.clone().map(|e| format!("BLE: {e}")))
                    })
                })
                .or_else(|| {
                    if !self.store.data.candidates.is_empty() && self.wizard.is_none() {
                        Some(
                        "上次配對未完成：先在裝置同按雙鍵五秒重置，再忘記該筆本機記錄後重新新增。"
                            .into(),
                    )
                    } else {
                        None
                    }
                }),
        }
    }
    fn setup(&mut self, op: &str, args: Value) -> Result<Value, String> {
        let result = self
            .link
            .as_mut()
            .ok_or_else(|| "ble_disconnected".to_string())
            .and_then(|link| link.setup(op, args));
        if matches!(op, "PREPARE" | "COMMIT" | "FINALIZE" | "CANCEL") {
            // Link::setup returns only internal protocol/transport labels.
            match &result {
                Ok(_) => self.pairing_log(&format!("op={op} reply_received=true")),
                Err(reason) => self.pairing_log(&format!("op={op} error={reason}")),
            }
        }
        result
    }

    fn ensure_cancel_safe(&self) -> Result<(), String> {
        if self.finalized
            || self.wizard.as_ref().is_some_and(|w| w.needs_physical_reset)
            || self.candidate.as_ref().is_some_and(|c| {
                matches!(c.state, PairState::CommittedWaitFinal | PairState::Paired)
            })
            || (self.candidate.is_some() && !self.link.as_ref().is_some_and(|l| l.usable()))
        {
            return Err("commit_uncertain_reset_required".into());
        }
        Ok(())
    }

    fn checked(&self, id: &Option<String>, revision: u64) -> Result<(), String> {
        if revision != self.revision {
            return Err("stale_ui_refresh_and_retry".into());
        }
        if let Some(w) = &self.wizard {
            if id.as_deref() != Some(&w.id) {
                return Err("stale_wizard".into());
            }
        }
        Ok(())
    }
    fn action(&mut self, a: Action) -> Result<Snapshot, String> {
        if let Some(e) = &self.store_error {
            return Err(e.clone());
        }
        self.checked(&a.wizard_id, a.expected_revision)?;
        let current = self
            .wizard
            .as_ref()
            .map(|w| w.stage.as_str())
            .unwrap_or("")
            .to_owned();
        match a.op.as_str() {
            "add" => {
                if !self.store.data.candidates.is_empty() {
                    return Err("previous_pairing_requires_device_reset_and_forget".into());
                }
                if self
                    .wizard
                    .as_ref()
                    .is_some_and(|w| !matches!(w.stage.as_str(), "done" | "canceled"))
                {
                    return Err("wizard_active".into());
                }
                self.link = None;
                self.candidate = None;
                self.finalized = false;
                self.finalize_nonces = None;
                self.wizard = Some(Wizard {
                    id: uuid::Uuid::new_v4().to_string(),
                    revision: self.revision,
                    target_id: None,
                    stage: "search".into(),
                    targets: Vec::new(),
                    networks: Vec::new(),
                    ble_runtime: false,
                    ble_progress: None,
                    transport: Transport::Wifi,
                    error: None,
                    needs_physical_reset: false,
                });
                self.wizard.as_mut().unwrap().targets = ble::scan()?;
            }
            "scan" if current == "search" => self.wizard.as_mut().unwrap().targets = ble::scan()?,
            "recheck_audio" => {
                let mut h = self.host.lock().map_err(|_| "host_lock")?;
                h.runtime.invalidate += 1;
                let mut b = h.bridge.lock().map_err(|_| "audio_lock")?;
                b.request_recheck(a.args["automatic"].as_bool() == Some(true));
            }
            "retry_receiver" => {
                self.host.lock().map_err(|_| "host_lock")?.retry = true;
            }
            "choose" if current == "search" => {
                let target = self
                    .wizard
                    .as_ref()
                    .unwrap()
                    .targets
                    .iter()
                    .find(|t| Some(t.id.as_str()) == a.args["id"].as_str())
                    .cloned()
                    .ok_or("unknown_target")?;
                self.stage("securing");
                self.wizard.as_mut().unwrap().target_id = Some(target.id.clone());
                self.link = Some(ble::Link::connect(&target)?);
                let hello = self.setup("HELLO", json!({}))?;
                let d = &hello["data"];
                if d["appProtocol"] != 1
                    || d["audio"] != "P8AU/1"
                    || !d["device"].as_str().is_some_and(|id| {
                        id.len() == 12
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
                    })
                    || !["identify1", "commit1", "combo1", "gate1"].iter().all(|c| {
                        d["capabilities"]
                            .as_array()
                            .is_some_and(|caps| caps.iter().any(|v| v == c))
                    })
                {
                    return Err("E21_incompatible_firmware".into());
                }
                // The protocol Wi-Fi MAC differs from the pinned BLE transport address.
                self.wizard.as_mut().unwrap().target_id =
                    Some(d["device"].as_str().unwrap().into());
                if !hello["tx"].is_null() {
                    return Err("existing_device_transaction_reset_required".into());
                }
                let capable = d["capabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|c| c == "bleRuntime1"));
                self.wizard.as_mut().unwrap().ble_runtime = capable;
                self.wizard.as_mut().unwrap().transport = if capable {
                    Transport::Ble
                } else {
                    Transport::Wifi
                };
                self.setup("IDENTIFY", json!({}))?;
                self.stage("identify");
            }
            "identify"
                if matches!(current.as_str(), "identify" | "error") && self.candidate.is_none() =>
            {
                self.setup("IDENTIFY", json!({}))?;
                self.stage("identify");
            }
            "transport_wifi" if current == "transport" => {
                self.wizard.as_mut().unwrap().transport = Transport::Wifi;
                self.stage("wifi");
            }
            "configure_ble" if current == "transport" => {
                if !self.wizard.as_ref().unwrap().ble_runtime {
                    return Err("E21_ble_firmware_upgrade_required".into());
                }
                let begin = self.setup("BEGIN", json!({}))?;
                let tx = begin["tx"]
                    .as_str()
                    .ok_or("missing_transaction")?
                    .to_owned();
                unhex(&tx, 16)?;
                let key = unhex(begin["data"]["key"].as_str().ok_or("missing_pair_key")?, 32)?;
                self.link.as_mut().ok_or("ble_disconnected")?.tx = Some(tx.clone());
                let device = self
                    .wizard
                    .as_ref()
                    .unwrap()
                    .target_id
                    .clone()
                    .ok_or("missing_device")?;
                let c = Record {
                    transport: Transport::Ble,
                    device: device.clone(),
                    pair_id: tx,
                    key,
                    ssid: String::new(),
                    name: format!("ESP32 {}", &device[6..]),
                    state: PairState::Prepared,
                };
                self.candidate = Some(c.clone());
                self.wizard.as_mut().unwrap().transport = Transport::Ble;
                let hn = hex(&random::<8>());
                let response = self.setup("SELECT_BLE", json!({"version":1,"hostNonce":hn}))?;
                let dn = response["data"]["deviceNonce"]
                    .as_str()
                    .ok_or("missing_device_nonce")?
                    .to_owned();
                unhex(&dn, 8)?;
                let context = format!("{}|{}|ble|1|{dn}|{hn}", c.device, c.pair_id);
                let expected = format!("BTSET1|D|{context}");
                let proof = response["data"]["proof"]
                    .as_str()
                    .ok_or("missing_ble_proof")?;
                if verified(&c.key, proof).is_none_or(|f| f.join("|") != expected) {
                    return Err("E12_ble_candidate_proof".into());
                }
                let response=self.setup("BLE_PROOF",json!({"deviceNonce":dn,"hostNonce":hn,"proof":sign(&c.key,&format!("BTSET1|H|{context}"))}))?;
                let proof = response["data"]["proof"]
                    .as_str()
                    .ok_or("missing_ble_ack")?;
                if verified(&c.key, proof)
                    .is_none_or(|f| f.join("|") != format!("BTSET1|A|{context}"))
                {
                    return Err("E12_ble_candidate_ack".into());
                }
                self.host
                    .lock()
                    .map_err(|_| "host_lock")?
                    .records_mut()
                    .insert(device, c);
                self.commit_candidate(dn, hn)?;
                // End setup before scanning runtime; existing peers continue in their own workers.
                self.link = None;
                self.stage("waiting_runtime");
                let device = self
                    .candidate
                    .as_ref()
                    .ok_or("missing_candidate")?
                    .device
                    .clone();
                let mut host = self.host.lock().map_err(|_| "host_lock")?;
                host.evidence.remove(&device);
                host.ble_pairing = Some(transport::RuntimePairing::new(device));
                if let Some(worker) = &host.ble_discovery_worker {
                    worker.unpark();
                }
            }
            "scan_wifi" if current == "wifi" => {
                let networks = self.scan_wifi()?;
                self.wizard.as_mut().unwrap().networks = networks;
            }
            "configure_wifi" if current == "wifi" => {
                if !self.host.lock().map_err(|_| "host_lock")?.wifi_ready {
                    return Err("receiver_not_ready_retry".into());
                }
                if a.args["consent"] != true {
                    return Err("wifi_sharing_consent_required".into());
                }
                let ssid = if let Some(raw) = a.args["ssidHex"].as_str() {
                    if raw.len() > 64 {
                        return Err("ssid_length".into());
                    }
                    unhex(raw, raw.len() / 2)?
                } else {
                    a.args["ssid"]
                        .as_str()
                        .ok_or("ssid_required")?
                        .as_bytes()
                        .to_vec()
                };
                let mut password = a.args["password"]
                    .as_str()
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec();
                if ssid.is_empty() || ssid.len() > 32 || password.len() > 64 {
                    password.zeroize();
                    return Err("wifi_length".into());
                }
                if self.candidate.is_none() {
                    let begin = self.setup("BEGIN", json!({}))?;
                    let tx = begin["tx"]
                        .as_str()
                        .ok_or("missing_transaction")?
                        .to_owned();
                    unhex(&tx, 16)?;
                    let key = unhex(begin["data"]["key"].as_str().ok_or("missing_pair_key")?, 32)?;
                    self.link.as_mut().unwrap().tx = Some(tx.clone());
                    let device = self
                        .wizard
                        .as_ref()
                        .unwrap()
                        .target_id
                        .clone()
                        .ok_or("missing_device")?;
                    let r = Record {
                        transport: Transport::Wifi,
                        device: device.clone(),
                        pair_id: tx,
                        key,
                        ssid: String::from_utf8_lossy(&ssid).into(),
                        name: format!("ESP32 {}", &device[6..]),
                        state: PairState::Prepared,
                    };
                    self.host
                        .lock()
                        .map_err(|_| "host_lock")?
                        .records_mut()
                        .insert(device, r.clone());
                    self.candidate = Some(r);
                } else {
                    let c = self.candidate.as_mut().ok_or("missing_candidate")?;
                    if c.state != PairState::Prepared
                        || self.store.data.candidates.contains_key(&c.device)
                    {
                        return Err("commit_uncertain_reset_required".into());
                    }
                    c.ssid = String::from_utf8_lossy(&ssid).into();
                    self.host
                        .lock()
                        .map_err(|_| "host_lock")?
                        .records_mut()
                        .insert(c.device.clone(), c.clone());
                }
                self.setup("HOST_CONFIG", json!({"controlPort":3335,"audioPort":3333}))?;
                let config = [blob(1, &ssid), blob(2, &password)].concat();
                password.zeroize();
                let link = self.link.as_mut().ok_or("ble_disconnected")?;
                let response = link.encrypted("prov-config", message(2, 12, &config))?;
                if number(bytes(&response, 13)?, 1)? != 0 {
                    return Err("E08_wifi_config_rejected".into());
                }
                let response = link.encrypted("prov-config", message(4, 14, &[]))?;
                if number(bytes(&response, 15)?, 1)? != 0 {
                    return Err("E08_wifi_apply_rejected".into());
                }
                self.stage("connecting");
            }
            "cancel" => {
                self.ensure_cancel_safe()?;
                self.stage("canceling");
                if self.link.as_ref().is_some_and(|l| l.usable()) {
                    self.setup("CANCEL", json!({}))?;
                } else if self.candidate.is_some() {
                    return Err("commit_uncertain_reset_required".into());
                }
                if let Some(c) = self.candidate.take() {
                    let mut next = self.store.data.clone();
                    next.candidates.remove(&c.device);
                    self.store.save(next)?;
                    self.restore_host();
                }
                self.link = None;
                self.stage("canceled");
            }
            "retry"
                if current == "error"
                    && self
                        .wizard
                        .as_ref()
                        .and_then(|w| w.error.as_ref())
                        .is_some_and(|e| e.code == "E08")
                    && self.candidate.is_some()
                    && self.link.as_ref().is_some_and(|l| l.usable()) =>
            {
                let c = self.candidate.as_ref().unwrap();
                if self.store.data.candidates.contains_key(&c.device) {
                    return Err("commit_uncertain_reset_required".into());
                }
                self.setup("WIFI_RETRY", json!({}))?;
                self.candidate.as_mut().unwrap().state = PairState::Prepared;
                self.stage("wifi");
            }
            "retry"
                if current == "error"
                    && self
                        .wizard
                        .as_ref()
                        .and_then(|w| w.error.as_ref())
                        .is_some_and(|e| e.code == "E09")
                    && self.candidate.is_some()
                    && self.link.as_ref().is_some_and(|l| l.usable()) =>
            {
                let c = self.candidate.as_mut().unwrap();
                if self.store.data.candidates.contains_key(&c.device) {
                    return Err("commit_uncertain_reset_required".into());
                }
                c.state = PairState::Prepared;
                self.host
                    .lock()
                    .map_err(|_| "host_lock")?
                    .records_mut()
                    .insert(c.device.clone(), c.clone());
                self.setup("HOST_CONFIG", json!({"controlPort":3335,"audioPort":3333}))?;
                self.stage("discovering");
            }
            "retry" if current == "error" => {
                // A fresh session cannot reuse any uncertain CTR state or candidate.
                self.ensure_cancel_safe()?;
                if self.link.as_ref().is_some_and(|l| l.usable()) {
                    self.setup("CANCEL", json!({}))?;
                }
                if let Some(c) = &self.candidate {
                    let mut next = self.store.data.clone();
                    next.candidates.remove(&c.device);
                    self.store.save(next)?;
                }
                self.link = None;
                self.candidate = None;
                self.restore_host();
                self.wizard = None;
                return self.action(Action {
                    op: "add".into(),
                    wizard_id: None,
                    expected_revision: self.revision,
                    args: json!({}),
                });
            }
            "reset_done"
                if matches!(current.as_str(), "error" | "requires_reset")
                    && a.args["confirmed"] == true =>
            {
                let mut next = self.store.data.clone();
                if let Some(c) = &self.candidate {
                    next.candidates.remove(&c.device);
                }
                self.store.save(next)?;
                self.link = None;
                self.candidate = None;
                self.restore_host();
                self.wizard = None;
                return self.action(Action {
                    op: "add".into(),
                    wizard_id: None,
                    expected_revision: self.revision,
                    args: json!({}),
                });
            }
            "back"
                if current == "transport"
                    || (current == "wifi"
                        && self.wizard.as_ref().is_some_and(|w| w.ble_runtime)
                        && self.candidate.is_none()) =>
            {
                if current == "transport" {
                    self.setup("IDENTIFY", json!({}))?;
                    self.stage("identify");
                } else {
                    self.stage("transport");
                }
            }
            "back" if current == "identify" => {
                self.link = None;
                self.wizard.as_mut().unwrap().target_id = None;
                self.stage("search");
            }
            "back" if current == "wifi" => {
                self.setup("IDENTIFY", json!({}))?;
                self.stage("identify");
            }
            "select" => {
                let id = a.args["id"].as_str().ok_or("device_required")?;
                if !self.store.data.pairs.contains_key(id) {
                    return Err("unknown_device".into());
                }
                if self.store.data.selected.as_deref() != Some(id) {
                    self.close_runtime()?;
                }
                let mut next = self.store.data.clone();
                next.selected = Some(id.into());
                self.store.save(next)?;
            }
            "disable" => {
                self.close_runtime()?;
                let mut next = self.store.data.clone();
                next.selected = None;
                self.store.save(next)?;
            }
            "later" if current == "done" => {
                self.wizard = None;
            }
            "rename" => {
                let id = a.args["id"].as_str().ok_or("device_required")?;
                let name = a.args["name"].as_str().ok_or("name_required")?.trim();
                if name.is_empty() || name.chars().count() > 64 {
                    return Err("name_length".into());
                }
                let mut next = self.store.data.clone();
                next.pairs.get_mut(id).ok_or("unknown_device")?.name = name.into();
                self.store.save(next)?;
            }
            "forget" => {
                if a.args["confirmed"] != true {
                    return Err("forget_confirmation_required".into());
                }
                let id = a.args["id"].as_str().ok_or("device_required")?;
                if self.store.data.selected.as_deref() == Some(id) {
                    self.close_runtime()?;
                }
                let mut next = self.store.data.clone();
                next.pairs.remove(id);
                next.candidates.remove(id);
                if next.selected.as_deref() == Some(id) {
                    next.selected = None;
                }
                self.store.save(next)?;
                self.restore_host();
            }
            _ => return Err("illegal_stage_command".into()),
        }
        {
            let mut h = self.host.lock().map_err(|_| "host_lock")?;
            if h.runtime.selected != self.store.data.selected {
                h.runtime.selected = self.store.data.selected.clone();
                h.runtime.invalidate += 1;
                runtime::close_bridge(&h.bridge);
            }
        }
        self.revision += 1;
        if let Some(w) = &mut self.wizard {
            w.revision = self.revision;
        }
        Ok(self.snapshot())
    }
    fn restore_host(&mut self) {
        if let Ok(mut h) = self.host.lock() {
            h.records = self
                .store
                .data
                .pairs
                .iter()
                .map(|(id, r)| (id.clone(), r.clone()))
                .collect::<std::collections::HashMap<_, _>>()
                .into();
            h.evidence.clear();
        }
    }
    fn close_runtime(&self) -> Result<(), String> {
        let mut h = self.host.lock().map_err(|_| "host_lock")?;
        h.runtime.invalidate += 1;
        h.runtime.cancelled = true;
        h.sessions.clear();
        runtime::close_bridge(&h.bridge);
        Ok(())
    }
    fn scan_wifi(&mut self) -> Result<Vec<Value>, String> {
        let l = self.link.as_mut().ok_or("ble_disconnected")?;
        let start = l.encrypted(
            "prov-scan",
            message(0, 10, &[num(1, 1), num(3, 4), num(4, 120)].concat()),
        )?;
        if number(&start, 2)? != 0 {
            return Err("E08_wifi_scan".into());
        }
        let status = l.encrypted("prov-scan", message(2, 12, &[]))?;
        if number(&status, 2)? != 0 {
            return Err("E08_wifi_scan".into());
        }
        let status = bytes(&status, 13)?;
        if number(status, 1)? != 1 {
            return Err("wifi_scan_pending".into());
        }
        let count = number(status, 2)?.min(64);
        let mut networks = Vec::new();
        for index in 0..count {
            let r = l.encrypted(
                "prov-scan",
                message(4, 14, &[num(1, index), num(2, 1)].concat()),
            )?;
            if number(&r, 2)? != 0 {
                return Err("E08_wifi_scan".into());
            }
            for entry in fields(bytes(&r, 15)?)?.into_iter().filter(|f| f.id == 1) {
                let raw = bytes(entry.bytes, 1)?;
                let channel = number(entry.bytes, 2)?;
                let auth = number(entry.bytes, 5)?;
                if raw.len() > 32 || !(1..=14).contains(&channel) {
                    continue;
                }
                networks.push(json!({"ssidHex":hex(raw),"name":String::from_utf8_lossy(raw),"channel":channel,"auth":auth,"supported":matches!(auth,0|3|4|6|7)}));
            }
        }
        Ok(networks)
    }
    fn commit_candidate(&mut self, dn: String, hn: String) -> Result<(), String> {
        self.finalize_nonces = Some((dn.clone(), hn.clone()));
        let args = json!({"deviceNonce":dn,"hostNonce":hn});
        self.stage("preparing");
        if self.setup("PREPARE", args.clone())?["result"] != "DEVICE_PREPARED" {
            return Err("prepare_not_confirmed".into());
        }
        let c = self.candidate.as_ref().ok_or("missing_candidate")?;
        let mut next = self.store.data.clone();
        next.candidates.insert(c.device.clone(), c.clone());
        self.store.save(next)?;
        self.stage("committing");
        self.candidate.as_mut().unwrap().state = PairState::CommittedWaitFinal;
        if self.setup("COMMIT", args.clone())?["result"] != "DEVICE_SAVED" {
            return Err("commit_not_confirmed".into());
        }
        let c = self.candidate.as_ref().unwrap();
        let mut next = self.store.data.clone();
        next.candidates.insert(c.device.clone(), c.clone());
        self.store.save(next)?;
        self.finalized = true;
        match self.setup("FINALIZE", args) {
            Ok(reply) if reply["result"] == "FINALIZED" => {
                self.pairing_log("finalize_reply_confirmed; awaiting signed transport proof")
            }
            _ => self.pairing_log("finalize_reply_unconfirmed; awaiting signed transport proof"),
        }
        Ok(())
    }
    fn tick(&mut self) -> Result<(), String> {
        let stage = self
            .wizard
            .as_ref()
            .map(|w| w.stage.as_str())
            .unwrap_or("")
            .to_owned();
        if !matches!(
            stage.as_str(),
            "identify"
                | "connecting"
                | "discovering"
                | "authenticating"
                | "waiting_wifi_only"
                | "waiting_runtime"
        ) {
            return Ok(());
        }
        if matches!(stage.as_str(), "waiting_wifi_only" | "waiting_runtime") {
            let c = self.candidate.as_ref().ok_or("missing_candidate")?;
            let (checks, elapsed, terminal_error) = {
                let h = self.host.lock().map_err(|_| "host_lock")?;
                let checks = h.evidence.get(&c.device).map(|p| {
                    (
                        p.pair_id == c.pair_id && p.transport == c.transport,
                        p.phase == "FINALIZED",
                        p.runtime_ready
                            && (c.transport == Transport::Wifi
                                || h.ble_pairing.as_ref().is_some_and(|d| {
                                    d.device == c.device && d.active_generation(p.ble_generation)
                                })),
                        completion_nonces(c.transport, self.finalize_nonces.as_ref(), p),
                        p.seen.elapsed() < Duration::from_secs(2),
                    )
                });
                let elapsed = if c.transport == Transport::Ble {
                    h.ble_pairing
                        .as_ref()
                        .filter(|p| p.device == c.device)
                        .map_or_else(|| self.stage_at.elapsed(), |p| p.began.elapsed())
                } else {
                    self.stage_at.elapsed()
                };
                let terminal_error = h.ble_pairing.as_ref()
                    .filter(|p| c.transport == Transport::Ble && p.device == c.device)
                    .and_then(|p| p.terminal_error);
                (checks, elapsed, terminal_error)
            };
            let window = if c.transport == Transport::Ble {
                transport::BLE_PAIRING_WINDOW
            } else {
                Duration::from_secs(15)
            };
            let proven = checks == Some((true, true, true, true, true))
                && (c.transport == Transport::Wifi || elapsed < window);
            if proven {
                let mut r = c.clone();
                r.state = PairState::Paired;
                let mut next = self.store.data.clone();
                next.candidates.remove(&r.device);
                if next.selected.as_deref() == Some(&r.device) {
                    next.selected = None;
                }
                next.pairs.insert(r.device.clone(), r.clone());
                self.store.save(next)?;
                let history = {
                    let mut h = self.host.lock().map_err(|_| "host_lock")?;
                    let history = if r.transport == Transport::Ble {
                        if let Some(worker) = &h.ble_discovery_worker {
                            worker.unpark();
                        }
                        h.ble_pairing.take().map(|p| p.history())
                    } else {
                        None
                    };
                    h.records_mut().insert(r.device.clone(), r);
                    if h.runtime.selected != self.store.data.selected {
                        h.runtime.selected = self.store.data.selected.clone();
                        h.runtime.invalidate += 1;
                        h.runtime.cancelled = true;
                        h.sessions.clear();
                        runtime::close_bridge(&h.bridge);
                    }
                    history
                };
                if let Some(history) = history {
                    self.pairing_log(&format!("ble_runtime_history {history}"));
                }
                self.candidate = None;
                self.link = None;
                self.stage("done");
                return Ok(());
            }
            if elapsed >= window || terminal_error.is_some() {
                if c.transport == Transport::Ble {
                    let reason = terminal_error
                        .or_else(|| {
                            self.host.lock().ok().and_then(|h| {
                                h.ble_pairing.as_ref().filter(|p| p.device == c.device).map(|p| {
                                    p.timeout(
                                        checks.is_some_and(|s| s.3),
                                        checks.is_some_and(|s| s.4),
                                    )
                                })
                            })
                        })
                        .unwrap_or("ble_runtime_discovery_timeout");
                    self.pairing_log(&format!(
                        "{reason} evidence(pair_transport,finalized,runtime_ready,session_proof,fresh)={checks:?}"
                    ));
                    self.pending_error = Some(DeviceError {
                        code: "E06".into(),
                        stage: "waiting_runtime".into(),
                        reason: reason.into(),
                        retry_action: "physical_reset".into(),
                        needs_physical_reset: true,
                    });
                } else {
                    self.pairing_log(&format!(
                        "wifi_only_timeout evidence(pair,finalized,wifi_only,session,fresh)={checks:?}"
                    ));
                }
                return Err("commit_uncertain_reset_required".into());
            }
            return Ok(());
        }
        let response = self.setup("STATUS", json!({}))?;
        if response["data"]["eventsOverflow"] == true {
            return Err("ble_events_overflow_retry".into());
        }
        if let Some(events) = response["events"].as_array() {
            for e in events {
                if let Some(code) = e["code"].as_str() {
                    if matches!(code, "E07" | "E08" | "E09" | "E12" | "HostError") {
                        self.pending_error = Some(DeviceError {
                            code: code.into(),
                            stage: e["stage"].as_str().unwrap_or("unknown").into(),
                            reason: e["reason"].as_str().unwrap_or("failed").into(),
                            retry_action: "retry".into(),
                            needs_physical_reset: false,
                        });
                        return Err(format!(
                            "{} / {} / {}",
                            code,
                            e["stage"].as_str().unwrap_or("unknown"),
                            e["reason"].as_str().unwrap_or("failed")
                        ));
                    }
                }
            }
        }
        if stage == "identify" {
            if response["stage"] == "wifi" {
                self.stage(if self.wizard.as_ref().unwrap().ble_runtime {
                    "transport"
                } else {
                    "wifi"
                });
            }
            return Ok(());
        }
        if let Some(s) = response["stage"].as_str() {
            if matches!(s, "connecting" | "discovering" | "authenticating") {
                self.stage(s);
            }
        }
        let c = self.candidate.as_ref().ok_or("missing_candidate")?;
        let evidence = self
            .host
            .lock()
            .map_err(|_| "host_lock")?
            .evidence
            .get(&c.device)
            .cloned();
        if let Some(p) = evidence.filter(|p| p.pair_id == c.pair_id && p.phase == "CANDIDATE") {
            self.commit_candidate(p.dn, p.hn)?;
            self.stage("waiting_wifi_only");
        }
        Ok(())
    }
}
fn completion_nonces(
    transport: Transport,
    expected: Option<&(String, String)>,
    p: &host::Evidence,
) -> bool {
    expected.is_some_and(|(dn, hn)| match transport {
        Transport::Wifi => p.dn == *dn && p.hn == *hn && p.final_proof.is_none(),
        Transport::Ble => p.final_proof.as_ref() == expected && p.dn != *dn && p.hn != *hn,
    })
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Action {
    op: String,
    wizard_id: Option<String>,
    expected_revision: u64,
    args: Value,
}
#[tauri::command]
pub async fn devices_wifi(
    app: AppHandle,
    webview: Webview,
    wizard_id: String,
    expected_revision: u64,
    consent: bool,
    ssid_hex: Option<String>,
) -> Result<Value, String> {
    crate::ensure_settings_webview(&webview)?;
    let engine = app.state::<Devices>().engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let e = engine.lock().map_err(|_| "devices_lock")?;
        e.checked(&Some(wizard_id), expected_revision)?;
        if e.wizard.as_ref().map(|w| w.stage.as_str()) != Some("wifi") {
            return Err("illegal_stage_command".into());
        }
        match ssid_hex {
            Some(ssid) => {
                if ssid.len() > 64 || ssid.is_empty() {
                    return Err("ssid_length".into());
                }
                unhex(&ssid, ssid.len() / 2)?;
                Ok(json!({"password":wifi::password(&ssid,consent)?}))
            }
            None => wifi::recommendation(),
        }
    })
    .await
    .map_err(|_| "devices_worker".to_string())?
}
#[tauri::command]
pub async fn devices_snapshot(app: AppHandle, webview: Webview) -> Result<Snapshot, String> {
    crate::ensure_settings_webview(&webview)?;
    let engine = app.state::<Devices>().engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .map_err(|_| "devices_lock".to_string())
            .map(|e| e.snapshot())
    })
    .await
    .map_err(|_| "devices_worker".to_string())?
}
#[tauri::command]
pub async fn devices_action(
    app: AppHandle,
    webview: Webview,
    action: Action,
) -> Result<Snapshot, String> {
    crate::ensure_settings_webview(&webview)?;
    let engine = app.state::<Devices>().engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _apartment = ble::Apartment::enter()?;
        let mut e = engine.lock().map_err(|_| "devices_lock")?;
        let cleanup = matches!(action.op.as_str(), "cancel" | "retry");
        let original = if cleanup {
            e.wizard.as_ref().and_then(|w| w.error.clone())
        } else {
            None
        };
        match e.action(action) {
            Ok(s) => Ok(s),
            Err(reason) => {
                if !matches!(
                    reason.as_str(),
                    "stale_ui_refresh_and_retry"
                        | "stale_wizard"
                        | "illegal_stage_command"
                        | "wifi_sharing_consent_required"
                        | "ssid_length"
                        | "wifi_length"
                        | "unknown_device"
                        | "name_length"
                        | "forget_confirmation_required"
                        | "receiver_not_ready_retry"
                ) {
                    e.fail(&reason);
                    if let (Some(mut original), Some(w)) = (original, e.wizard.as_mut()) {
                        original.needs_physical_reset = w.needs_physical_reset;
                        if w.needs_physical_reset {
                            original.retry_action = "physical_reset".into();
                        }
                        let original_reason = original.reason.clone();
                        w.error = Some(original);
                        return Err(original_reason);
                    }
                }
                Err(reason)
            }
        }
    })
    .await
    .map_err(|_| "devices_worker".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        engine: Engine,
        root: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    fn fixture() -> Fixture {
        let root =
            std::env::temp_dir().join(format!("gptw-transaction-test-{}", uuid::Uuid::new_v4()));
        let mut store = Store::load(root.join("pairs.bin")).unwrap();
        let old = Record {
            transport: Transport::Wifi,
            device: "AABBCCDDEEFF".into(),
            pair_id: "01".repeat(16),
            key: vec![1; 32],
            ssid: "old".into(),
            name: "old".into(),
            state: PairState::Paired,
        };
        let candidate = Record {
            transport: Transport::Wifi,
            device: old.device.clone(),
            pair_id: "02".repeat(16),
            key: vec![2; 32],
            ssid: "new".into(),
            name: "new".into(),
            state: PairState::CommittedWaitFinal,
        };
        let mut data = store.data.clone();
        data.pairs.insert(old.device.clone(), old);
        data.candidates
            .insert(candidate.device.clone(), candidate.clone());
        store.save(data).unwrap();
        Fixture {
            root,
            engine: Engine {
                store,
                store_error: None,
                host: Arc::new(Mutex::new(host::HostState::default())),
                wizard: Some(Wizard {
                    id: "test".into(),
                    revision: 0,
                    target_id: Some(candidate.device.clone()),
                    stage: "waiting_wifi_only".into(),
                    targets: Vec::new(),
                    networks: Vec::new(),
                    ble_runtime: false,
                    ble_progress: None,
                    transport: Transport::Wifi,
                    error: None,
                    needs_physical_reset: false,
                }),
                link: None,
                candidate: Some(candidate),
                revision: 0,
                stage_at: Instant::now(),
                finalized: true,
                finalize_nonces: Some(("11".repeat(8), "22".repeat(8))),
                pending_error: None,
            },
        }
    }
    fn evidence() -> host::Evidence {
        host::Evidence {
            pair_id: "02".repeat(16),
            dn: "11".repeat(8),
            hn: "22".repeat(8),
            phase: "FINALIZED".into(),
            runtime_ready: true,
            ble_generation: None,
            transport: Transport::Wifi,
            final_proof: None,
            seen: Instant::now(),
        }
    }
    #[test]
    fn indicator_and_settings_share_fresh_authenticated_link_for_both_transports() {
        for transport in [Transport::Wifi, Transport::Ble] {
            for failure in 0..9 {
                let mut f = fixture();
                let r = f.engine.store.data.pairs.values().next().unwrap();
                let mut h = f.engine.host.lock().unwrap();
                h.ready = true;
                let mut r = r.clone();
                r.transport = transport;
                let mut p = evidence();
                p.pair_id = r.pair_id.clone();
                p.transport = transport;
                match failure {
                    1 => h.ready = false,
                    2 => p.pair_id = "wrong".into(),
                    3 => p.transport = if transport == Transport::Wifi { Transport::Ble } else { Transport::Wifi },
                    4 => p.phase = "PREPARED".into(),
                    5 => p.runtime_ready = false,
                    6 => p.seen -= Duration::from_secs(2),
                    7 => p.phase = "PAIRED".into(),
                    _ => {}
                }
                h.runtime.selected = Some(r.device.clone());
                h.records_mut().insert(r.device.clone(), r.clone());
                if failure != 8 { h.evidence.insert(r.device.clone(), p); }
                // Match the persisted transport used by Settings.
                drop(h);
                let e = &mut f.engine;
                e.store.data.pairs.insert(r.device.clone(), r.clone());
                let h = e.host.lock().unwrap();
                let (_, online, _, meta) = indicator_inputs(&h);
                assert_eq!(online, failure == 0 || failure == 7, "failure={failure}");
                assert_eq!(online, link_eligible(&h, &r));
                assert_eq!(meta, Some(if transport == Transport::Wifi { "wifi" } else { "ble" }));
                drop(h);
                let settings = e.snapshot();
                assert_eq!(settings.devices[0]["hostAuth"], online);
                assert_eq!(settings.devices[0]["link"], if online { "Online" } else { "Offline" });
            }
        }
    }

    #[test]
    fn indicator_ignores_other_peers_and_ptt_gate_and_uses_bridge_readiness() {
        use crate::esp32_indicator::Status;
        let f = fixture();
        let mut h = f.engine.host.lock().unwrap();
        h.ready = true;
        let r = f.engine.store.data.pairs.values().next().unwrap().clone();
        let mut p = evidence();
        p.pair_id = r.pair_id.clone();
        h.records_mut().insert(r.device.clone(), r.clone());
        h.evidence.insert(r.device.clone(), p);
        let status = |h: &host::HostState| {
            let (selected, online, audio, _) = indicator_inputs(h);
            Status::current(selected.is_some(), online, audio)
        };
        h.bridge.lock().unwrap().status = "Ready".into();
        assert_eq!(status(&h), Status::Inactive); // An online peer is not selected.
        h.runtime.selected = Some("other-offline-peer".into());
        assert_eq!(status(&h), Status::Offline); // Audio cannot override offline.
        h.runtime.selected = Some(r.device.clone());
        for gate in [false, true, false] {
            h.bridge.lock().unwrap().gate = gate;
            assert_eq!(status(&h), Status::Online);
        }
        h.bridge.lock().unwrap().recheck = true;
        assert_eq!(status(&h), Status::AudioUnready);
        h.bridge.lock().unwrap().recheck = false;
        h.bridge.lock().unwrap().status = "Unavailable: cable_input_missing".into();
        assert_eq!(status(&h), Status::AudioUnready);
        h.ready = false;
        assert_eq!(status(&h), Status::Offline);
        h.runtime.selected = None;
        assert_eq!(status(&h), Status::Inactive);
    }

    #[test]
    fn ble_completion_requires_transaction_role_original_finalization_and_fresh_new_session() {
        for failure in 0..11 {
            let mut f = fixture();
            let e = &mut f.engine;
            e.candidate.as_mut().unwrap().transport = Transport::Ble;
            e.wizard.as_mut().unwrap().stage = "waiting_runtime".into();
            let mut p = evidence();
            p.transport = Transport::Ble;
            p.final_proof = e.finalize_nonces.clone();
            p.dn = "33".repeat(8);
            p.hn = "44".repeat(8);
            p.ble_generation = Some(1);
            let mut pairing = transport::RuntimePairing::new("AABBCCDDEEFF".into());
            pairing.generation = 1;
            pairing.link_alive = Some(Arc::new(AtomicBool::new(failure != 9)));
            if failure == 10 {
                pairing.began -= transport::BLE_PAIRING_WINDOW;
            }
            e.host.lock().unwrap().ble_pairing = Some(pairing);
            match failure {
                1 => p.transport = Transport::Wifi,
                2 => p.pair_id = "99".repeat(16),
                3 => p.final_proof = Some(("55".repeat(8), "66".repeat(8))),
                4 => p.final_proof = None,
                5 => p.phase = "PAIRED".into(),
                6 => p.runtime_ready = false,
                7 => p.seen = Instant::now() - Duration::from_secs(3),
                8 => p.ble_generation = Some(0),
                _ => {}
            }
            e.host
                .lock()
                .unwrap()
                .evidence
                .insert("AABBCCDDEEFF".into(), p);
            let result = e.tick();
            if failure == 10 {
                assert_eq!(
                    result.as_ref().err().map(String::as_str),
                    Some("commit_uncertain_reset_required")
                );
                e.fail(result.unwrap_err().as_str());
                assert_eq!(e.wizard.as_ref().unwrap().stage, "requires_reset");
                continue;
            }
            result.unwrap();
            assert_eq!(
                e.wizard.as_ref().unwrap().stage.as_str(),
                if failure == 0 {
                    "done"
                } else {
                    "waiting_runtime"
                }
            );
        }
        let mut p = evidence();
        p.transport = Transport::Ble;
        let expected = (p.dn.clone(), p.hn.clone());
        p.final_proof = Some(expected.clone());
        assert!(!completion_nonces(Transport::Ble, Some(&expected), &p));
    }

    #[test]
    fn completion_requires_both_proofs_and_exact_session() {
        let mut f = fixture();
        let e = &mut f.engine;
        let mut cases = Vec::new();
        let mut p = evidence();
        p.runtime_ready = false;
        cases.push(p);
        let mut p = evidence();
        p.phase = "PAIRED".into();
        cases.push(p);
        let mut p = evidence();
        p.pair_id = "03".repeat(16);
        cases.push(p);
        let mut p = evidence();
        p.hn = "33".repeat(8);
        cases.push(p);
        let mut p = evidence();
        p.seen = Instant::now() - Duration::from_secs(3);
        cases.push(p);
        for proof in cases {
            e.host
                .lock()
                .unwrap()
                .evidence
                .insert("AABBCCDDEEFF".into(), proof);
            e.tick().unwrap();
            assert_eq!(e.store.data.pairs["AABBCCDDEEFF"].key, vec![1; 32]);
            assert_eq!(e.wizard.as_ref().unwrap().stage, "waiting_wifi_only");
        }
        e.host
            .lock()
            .unwrap()
            .evidence
            .insert("AABBCCDDEEFF".into(), evidence());
        e.tick().unwrap();
        assert_eq!(e.store.data.pairs["AABBCCDDEEFF"].key, vec![2; 32]);
        assert!(e.store.data.candidates.is_empty());
        assert_eq!(e.wizard.as_ref().unwrap().stage, "done");
        assert!(e.store.data.selected.is_none());
    }
    #[test]
    fn every_pending_disk_state_is_quarantined_after_restart() {
        for state in [
            PairState::Prepared,
            PairState::CommittedWaitFinal,
            PairState::Quarantined,
        ] {
            let mut f = fixture();
            let mut data = f.engine.store.data.clone();
            data.candidates.get_mut("AABBCCDDEEFF").unwrap().state = state;
            f.engine.store.save(data).unwrap();
            let loaded = Store::load(f.engine.store.path.clone()).unwrap();
            assert_eq!(
                loaded.data.candidates["AABBCCDDEEFF"].state,
                PairState::Quarantined
            );
            assert_eq!(loaded.data.pairs["AABBCCDDEEFF"].key, vec![1; 32]);
        }
    }
    #[test]
    fn final_disk_failure_cannot_replace_old_credentials_or_report_done() {
        let mut f = fixture();
        let original = f.engine.store.path.clone();
        let before = std::fs::read(&original).unwrap();
        let blocker = f.root.join("directory");
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("keep"), b"test").unwrap();
        f.engine.store.path = blocker;
        f.engine
            .host
            .lock()
            .unwrap()
            .evidence
            .insert("AABBCCDDEEFF".into(), evidence());
        let reason = f.engine.tick().unwrap_err();
        f.engine.fail(&reason);
        assert_eq!(std::fs::read(original).unwrap(), before);
        assert_eq!(f.engine.store.data.pairs["AABBCCDDEEFF"].key, vec![1; 32]);
        assert_eq!(f.engine.wizard.as_ref().unwrap().stage, "requires_reset");
        assert!(f.engine.host.lock().unwrap().records.is_empty());
    }
    #[test]
    fn cancel_after_commit_requires_reset_without_ble_write() {
        let mut f = fixture();
        let e = &mut f.engine;
        let result = e.action(Action {
            op: "cancel".into(),
            wizard_id: Some("test".into()),
            expected_revision: 0,
            args: json!({}),
        });
        assert_eq!(
            result.err().as_deref(),
            Some("commit_uncertain_reset_required")
        );
        assert_eq!(e.wizard.as_ref().unwrap().stage, "waiting_wifi_only");
        assert!(!e.store.data.candidates.is_empty());
    }

    #[test]
    fn stale_ui_does_not_advance_a_transaction() {
        let mut f = fixture();
        assert!(f
            .engine
            .action(Action {
                op: "cancel".into(),
                wizard_id: Some("test".into()),
                expected_revision: 9,
                args: json!({})
            })
            .is_err());
        assert_eq!(f.engine.wizard.as_ref().unwrap().stage, "waiting_wifi_only");
    }
    #[test]
    fn reset_key_cannot_authenticate_an_old_host() {
        let packet = sign(
            &[2; 32],
            "P6|P|AABBCCDDEEFF|1111111111111111|2222222222222222",
        );
        assert!(verified(&[1; 32], &packet).is_none());
    }
    #[test]
    fn replacing_a_previously_selected_pair_requires_explicit_selection_again() {
        let mut f = fixture();
        let mut data = f.engine.store.data.clone();
        data.selected = Some("AABBCCDDEEFF".into());
        f.engine.store.save(data).unwrap();
        f.engine
            .host
            .lock()
            .unwrap()
            .evidence
            .insert("AABBCCDDEEFF".into(), evidence());
        f.engine.tick().unwrap();
        assert!(f.engine.store.data.selected.is_none());
    }

    #[test]
    fn settings_select_alternates_ble_and_wifi_without_old_session_or_open_gate() {
        let mut f = fixture();
        f.engine.wizard = None;
        f.engine.candidate = None;
        let mut data = f.engine.store.data.clone();
        data.candidates.clear();
        let wifi = "AABBCCDDEEFF";
        let ble = "112233445566";
        let mut other = data.pairs[wifi].clone();
        other.device = ble.into();
        other.transport = Transport::Ble;
        other.ssid.clear();
        data.pairs.insert(ble.into(), other);
        data.selected = Some(wifi.into());
        f.engine.store.save(data).unwrap();
        f.engine.restore_host();
        for (rev, next) in [ble, wifi].into_iter().cycle().take(20).enumerate() {
            let old = f.engine.store.data.selected.clone().unwrap();
            {
                let mut h = f.engine.host.lock().unwrap();
                h.runtime.selected = Some(old.clone());
                h.runtime.cancelled = false;
                h.sessions.insert(old, ("dn".into(), "hn".into()));
                h.bridge.lock().unwrap().gate = true;
            }
            let snapshot = f.engine.action(Action {
                op: "select".into(),
                wizard_id: None,
                expected_revision: rev as u64,
                args: json!({"id": next}),
            }).unwrap();
            assert_eq!(snapshot.selected_id.as_deref(), Some(next));
            let h = f.engine.host.lock().unwrap();
            assert!(h.runtime.cancelled && h.sessions.is_empty());
            assert!(!h.bridge.lock().unwrap().gate);
            assert_eq!(h.records[next].transport, if next == wifi { Transport::Wifi } else { Transport::Ble });
        }
    }

    #[test]
    fn switching_and_forgetting_cancel_before_persisting_and_never_fail_over() {
        let mut f = fixture();
        f.engine.wizard = None;
        f.engine.candidate = None;
        let mut data = f.engine.store.data.clone();
        data.candidates.clear();
        let mut second = data.pairs["AABBCCDDEEFF"].clone();
        second.device = "112233445566".into();
        data.pairs.insert(second.device.clone(), second);
        data.selected = Some("AABBCCDDEEFF".into());
        f.engine.store.save(data).unwrap();
        {
            let mut h = f.engine.host.lock().unwrap();
            h.runtime.selected = Some("AABBCCDDEEFF".into());
            h.runtime.cancelled = false;
            h.sessions
                .insert("AABBCCDDEEFF".into(), ("old_dn".into(), "old_hn".into()));
            h.bridge.lock().unwrap().gate = true;
        }
        f.engine
            .action(Action {
                op: "select".into(),
                wizard_id: None,
                expected_revision: 0,
                args: json!({"id":"112233445566"}),
            })
            .unwrap();
        {
            let h = f.engine.host.lock().unwrap();
            assert!(h.runtime.cancelled);
            assert!(h.sessions.is_empty());
            assert!(!h.bridge.lock().unwrap().gate);
        }
        let loaded = Store::load(f.engine.store.path.clone()).unwrap();
        assert_eq!(loaded.data.selected.as_deref(), Some("112233445566"));
        assert!(f
            .engine
            .snapshot()
            .devices
            .iter()
            .all(|d| d["hostAuth"] == false));
        assert_eq!(
            f.engine.snapshot().selected_id.as_deref(),
            Some("112233445566")
        );
        f.engine
            .action(Action {
                op: "forget".into(),
                wizard_id: None,
                expected_revision: 1,
                args: json!({"id":"112233445566", "confirmed":true}),
            })
            .unwrap();
        let loaded = Store::load(f.engine.store.path.clone()).unwrap();
        assert!(loaded.data.selected.is_none());
        assert!(!loaded.data.pairs.contains_key("112233445566"));
        assert_eq!(loaded.data.pairs["AABBCCDDEEFF"].key, vec![1; 32]);
    }
}
