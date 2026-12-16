use super::{audio::Bridge, control::Kind};
use crate::{audio_diagnostics as diagnostics, provider::Provider};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use tauri::{AppHandle, Manager};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub device: String,
    pub pair_id: String,
    pub dn: String,
    pub hn: String,
    pub press: u32,
}
impl Identity {
    pub fn token(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.device, self.pair_id, self.dn, self.hn, self.press
        )
    }
}
#[derive(Clone)]
pub struct Input {
    pub identity: Identity,
    pub seq: u32,
    pub segment: u32,
    pub kind: Kind,
    pub suppress: bool,
    pub raw_authorization: Option<(u64, u64)>,
}
pub struct Live {
    pub identity: Identity,
    pub segment: u32,
    pub held: bool,
    pub paused: bool,
    pub suppress: bool,
}
pub struct Lease {
    pub identity: Identity,
    pub tab: usize,
    pub generation: usize,
    pub route: String,
    pub applied: bool,
    pub capture: bool,
    pub attempt: String,
    start_clicked: bool,
    origin: url::Origin,
    provider: Provider,
    created: Instant,
    diagnostic_count: u8,
}

impl Lease {
    pub(super) fn audio_verified(&self) -> bool {
        self.applied && self.start_clicked && self.capture
    }

    fn log(&mut self, event: &str, details: impl Serialize) {
        if !diagnostics::enabled() || self.diagnostic_count >= 24 {
            return;
        }
        self.diagnostic_count += 1;
        diagnostics::log(
            event,
            json!({
                "provider": self.provider.id(), "tab": self.tab, "generation": self.generation,
                "attempt": self.attempt, "elapsedMs": self.created.elapsed().as_millis(),
                "details": details,
            }),
        );
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Processing {
    echo_cancellation: Option<bool>,
    noise_suppression: Option<bool>,
    auto_gain_control: Option<bool>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum CaptureFailure {
    Permission,
    Unavailable,
    Mismatch,
    Capture,
    Constraints,
    ProcessingUnsupported,
    ProcessingUnverified,
    ProcessingEnabled,
    Ended,
    Busy,
    InventoryAmbiguous,
    InventoryMissing,
    InventoryUnavailable,
}

impl CaptureFailure {
    fn code(self) -> &'static str {
        match self {
            Self::Permission => "capture_permission_denied",
            Self::Unavailable => "capture_device_unavailable",
            Self::Mismatch => "capture_device_mismatch",
            Self::Capture => "capture_failed",
            Self::Constraints => "capture_constraints_rejected",
            Self::ProcessingUnsupported => "capture_processing_unsupported",
            Self::ProcessingUnverified => "capture_processing_unverified",
            Self::ProcessingEnabled => "capture_processing_enabled",
            Self::Ended => "capture_track_ended",
            Self::Busy => "inventory_permission_pending",
            Self::InventoryAmbiguous => "capture_inventory_ambiguous",
            Self::InventoryMissing => "capture_inventory_missing",
            Self::InventoryUnavailable => "capture_inventory_unavailable",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CaptureEvidence {
    supported: Option<Processing>,
    requested: Option<Processing>,
    settings: Option<Processing>,
    exact_id_match: Option<bool>,
    live: Option<bool>,
    muted: Option<bool>,
    reason: Option<CaptureFailure>,
}

impl CaptureEvidence {
    fn verified(&self) -> bool {
        self.reason.is_none()
            && self.exact_id_match == Some(true)
            && self.live == Some(true)
            && self
                .supported
                .as_ref()
                .is_some_and(|p| p.echo_cancellation == Some(true))
            && self.requested.as_ref().is_some_and(|p| {
                p.echo_cancellation == Some(false)
                    && p.noise_suppression == Some(false)
                    && p.auto_gain_control == Some(false)
            })
            && self.settings.as_ref().is_some_and(|p| {
                p.echo_cancellation == Some(false)
                    && p.noise_suppression != Some(true)
                    && p.auto_gain_control != Some(true)
            })
    }
}
#[derive(Default)]
pub struct Runtime {
    pub selected: Option<String>,
    pub live: Option<Live>,
    pub lease: Option<Lease>,
    pub invalidate: u64,
    pub cancelled: bool,
    pub cancelled_press: Option<Identity>,
    pub route_error: Option<String>,
}

pub fn dispatch(app: &AppHandle, input: Input) {
    dispatch_guarded(app, input, None);
}
pub(super) fn dispatch_guarded(
    app: &AppHandle,
    input: Input,
    guard: Option<crate::switch_tabs_gesture::Validator>,
) {
    let target = app.clone();
    let _ = app.run_on_main_thread(move || {
        if guard.as_ref().is_some_and(|g| !g()) {
            return;
        }
        let state = target.state::<super::Devices>();
        let valid = state.host.lock().is_ok_and(|h| {
            if matches!(
                input.kind,
                Kind::SwitchDown
                    | Kind::SwitchUp
                    | Kind::SwitchCancel
                    | Kind::SwitchLegacy
                    | Kind::TabDown
                    | Kind::TabUp
                    | Kind::TabCancel
                    | Kind::TabHold
            ) {
                false // Tab switching is dispatched directly by the control receiver.
            } else if input.kind == Kind::Cancel {
                h.runtime
                    .live
                    .as_ref()
                    .map(|l| &l.identity)
                    .or(h.runtime.cancelled_press.as_ref())
                    .or_else(|| h.runtime.lease.as_ref().map(|l| &l.identity))
                    == Some(&input.identity)
            } else if input.kind == Kind::Submit {
                super::workstation::ready()
                    && h.runtime.selected.as_deref() == Some(&input.identity.device)
                    && h.sessions.get(&input.identity.device)
                        == Some(&(input.identity.dn.clone(), input.identity.hn.clone()))
            } else {
                !h.runtime.cancelled
                    && super::workstation::ready()
                    && h.runtime.live.as_ref().is_some_and(|l| {
                        l.identity == input.identity
                            && input.seq >= input.identity.press
                            && input.segment >= input.identity.press
                            && input
                                .raw_authorization
                                .is_none_or(|(revision, os_generation)| {
                                    h.runtime.invalidate == revision
                                        && super::workstation::generation() == os_generation
                                        && h.runtime.selected.as_deref()
                                            == Some(input.identity.device.as_str())
                                        && h.sessions.get(&input.identity.device).is_some_and(
                                            |(dn, hn)| {
                                                *dn == input.identity.dn && *hn == input.identity.hn
                                            },
                                        )
                                })
                    })
            }
        });
        if !valid {
            return;
        }
        let tracker = &target.state::<crate::PttState>().0;
        if input.suppress && input.kind != Kind::Down {
            tracker
                .device_suppress_send
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tracker.clear_deferred_submits();
        }
        match input.kind {
            Kind::SwitchDown
            | Kind::SwitchUp
            | Kind::SwitchCancel
            | Kind::SwitchLegacy
            | Kind::TabDown
            | Kind::TabUp
            | Kind::TabCancel
            | Kind::TabHold => {
                unreachable!()
            }
            Kind::Down => {
                let before = tracker.generation.load(std::sync::atomic::Ordering::SeqCst);
                crate::handle_ptt_event(
                    &target,
                    crate::PttEvent::Down(crate::PttSource::Device),
                    tracker,
                );
                if input.suppress
                    && tracker.generation.load(std::sync::atomic::Ordering::SeqCst) != before
                {
                    tracker
                        .device_suppress_send
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    tracker.clear_deferred_submits();
                }
            }
            Kind::Up => crate::handle_ptt_event(
                &target,
                crate::PttEvent::Up(crate::PttSource::Device),
                tracker,
            ),
            Kind::Submit => {
                if target
                    .state::<crate::TrayVisibilityState>()
                    .tray_hidden
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    crate::handle_ptt_event(&target, crate::PttEvent::SubmitDevice, tracker);
                    return;
                }
                let tab = match tracker
                    .capture_independent_device_submit(crate::active_tab_id(&target))
                {
                    crate::DeviceSubmitTarget::Tab(tab) => Some(tab),
                    crate::DeviceSubmitTarget::None => None,
                    _ => return,
                };
                crate::handle_ptt_event(&target, crate::PttEvent::SubmitDeviceAt(tab), tracker);
            }
            Kind::Pause | Kind::Resume => {
                tracker
                    .device_suppress_send
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracker.clear_deferred_submits();
                if tracker
                    .clicked_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 0
                {
                    if input.raw_authorization.is_none() {
                        fault(&target, "combo_before_start");
                    } else if input.kind == Kind::Resume {
                        crate::resume_unstarted_device_ptt(&target, tracker);
                    }
                }
            }
            Kind::FinishNoSend => {
                tracker
                    .device_suppress_send
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracker.clear_deferred_submits();
                crate::handle_ptt_event(
                    &target,
                    crate::PttEvent::Up(crate::PttSource::Device),
                    tracker,
                );
            }
            Kind::Cancel => {
                revoke_route(&target, None);
                tracker.clear_deferred_submits();
                crate::handle_ptt_event(&target, crate::PttEvent::CancelDevice, tracker);
            }
        }
    });
}

// Returns false while Applied is pending. This function never changes the
// persistent preference or another tab's/Voice's microphone policy.
pub fn prepare_route(app: &AppHandle, tab: usize, generation: usize) -> bool {
    let Some(w) = crate::get_tab_webview(app, tab) else {
        return false;
    };
    let Some(provider) = crate::tab_provider(app, tab) else {
        return false;
    };
    let Ok(url) = w.url() else { return false };
    if !provider.trusts_url(&url) {
        return false;
    }
    let state = app.state::<super::Devices>();
    let Ok(mut h) = state.host.lock() else {
        return false;
    };
    let Some(live) = &h.runtime.live else {
        return false;
    };
    if !live.held || live.paused || h.runtime.cancelled || !super::workstation::ready() {
        return false;
    }
    if let Some(l) = &h.runtime.lease {
        return l.identity == live.identity
            && l.tab == tab
            && l.generation == generation
            && l.applied
            && h.bridge.lock().is_ok_and(|b| b.ready());
    }
    if cfg!(target_os = "macos")
        && app
            .state::<crate::microphone_inventory::InventoryBridge>()
            .access_pending()
    {
        drop(h);
        crate::microphone_inventory::show_ptt_error(app, Some(tab), "inventory_permission_pending");
        return false;
    }
    let identity = live.identity.clone();
    let label = {
        let Ok(b) = h.bridge.lock() else {
            return false;
        };
        if !b.ready() || (cfg!(target_os = "macos") && b.route_label.is_none()) {
            return false;
        }
        b.route_label.clone()
    };
    let route = uuid::Uuid::new_v4().to_string();
    h.runtime.lease = Some(Lease {
        identity,
        tab,
        generation,
        route: route.clone(),
        applied: false,
        capture: false,
        attempt: String::new(),
        start_clicked: false,
        origin: url.origin(),
        provider,
        created: Instant::now(),
        diagnostic_count: 0,
    });
    drop(h);
    {
        let encoded = serde_json::to_string(&route).unwrap();
        let label = serde_json::to_string(&label).unwrap();
        let origin = serde_json::to_string(&url.origin().ascii_serialization()).unwrap();
        let token = serde_json::to_string(&crate::microphone_script_token()).unwrap();
        if w.eval(&format!(
            "if (location.origin === {origin}) window.__GPT_WRAPPER_MIC_ROUTE__?.installDictationLease({encoded}, {label}, {token});"
        ))
        .is_ok()
        {
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let state = app.state::<super::Devices>();
                if let Ok(mut h) = state.host.lock() {
                    if h.runtime.lease.as_ref().is_some_and(|l| {
                        l.route == route && !l.audio_verified()
                    }) {
                        fault_locked(&mut h, "route_or_start_timeout");
                    }
                };
            });
            return false;
        }
    }
    fault(app, "route_unavailable");
    false
}
pub fn route_ready(app: &AppHandle, tab: usize) -> Option<bool> {
    let state = app.state::<super::Devices>();
    let h = state.host.lock().ok()?;
    h.runtime.lease.as_ref().filter(|l| l.tab == tab).map(|l| {
        l.applied
            && h.bridge.lock().is_ok_and(|b| b.ready())
            && !h.runtime.cancelled
            && super::workstation::ready()
            && h.runtime
                .live
                .as_ref()
                .is_some_and(|s| s.identity == l.identity && s.held && !s.paused)
    })
}
pub fn start_clicked(app: &AppHandle, tab: usize, generation: usize) {
    if let Ok(mut h) = app.state::<super::Devices>().host.lock() {
        if let Some(l) = &mut h.runtime.lease {
            if l.tab == tab && l.generation == generation {
                l.start_clicked = true;
                l.log("startClicked", ());
            }
        }
    }
}
pub fn route_message(app: &AppHandle, tab: usize, source: &str, value: &Value) -> bool {
    if value["kind"] != "gpt-wrapper-device-route" {
        return false;
    }
    let state = app.state::<super::Devices>();
    let Ok(mut h) = state.host.lock() else {
        return true;
    };
    if h.runtime.cancelled {
        return true;
    }
    let Some(lease) = &mut h.runtime.lease else {
        return true;
    };
    if lease.tab != tab
        || value["lease"].as_str() != Some(&lease.route)
        || !url::Url::parse(source).is_ok_and(|url| url.origin() == lease.origin)
    {
        return true;
    }
    let tracker = &app.state::<crate::PttState>().0;
    let event = value["event"].as_str();
    // A delayed fault can still suppress device Send while Finish is in flight.
    // Only a held generation can gain verification or open the audio gate.
    if !tracker.is_current(tab, lease.generation)
        && !(cfg!(target_os = "macos")
            && matches!(event, Some("failed" | "revoked"))
            && tracker
                .device_finish_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                == lease.generation
            && tracker
                .finish_in_flight
                .load(std::sync::atomic::Ordering::SeqCst)
                == lease.generation
            && tracker
                .finish_tab_id
                .load(std::sync::atomic::Ordering::SeqCst)
                == tab)
    {
        return true;
    }
    let attempt = value["attempt"].as_str().unwrap_or_default();
    let current_attempt = !attempt.is_empty() && attempt == lease.attempt;
    let evidence = || CaptureEvidence::deserialize(&value["evidence"]).ok();
    match event {
        Some("applied") if !lease.applied => {
            lease.applied = true;
            lease.log("applied", ());
            let generation = lease.generation;
            drop(h);
            if let Some(w) = crate::get_tab_webview(app, tab) {
                crate::schedule_ptt_start(w, tracker.clone(), tab, generation, true);
            }
        }
        Some("attempt")
            if lease.applied && lease.start_clicked && newer_attempt(attempt, &lease.attempt) =>
        {
            lease.attempt = attempt.into();
            let was_verified = lease.capture;
            lease.capture = false;
            lease.log("attempt", ());
            if was_verified || cfg!(target_os = "macos") {
                if let Ok(mut bridge) = h.bridge.lock() {
                    bridge.close();
                }
            }
        }
        Some("captureVerified") if lease.applied && current_attempt => {
            let evidence = evidence();
            if !cfg!(target_os = "macos")
                || evidence.as_ref().is_some_and(CaptureEvidence::verified)
            {
                lease.capture = true;
                lease.log("verified", evidence.as_ref());
                // Capture can win the race with the Finish control. Drain any
                // queued release exactly once, outside the host lock.
                let generation = lease.generation;
                drop(h);
                crate::complete_ptt_start(app, tracker, generation);
            } else {
                fault_locked(&mut h, "capture_processing_unverified");
            }
        }
        Some("captureRequested" | "muted") if current_attempt && diagnostics::enabled() => {
            lease.log(
                if value["event"] == "muted" {
                    "muted"
                } else {
                    "captureRequested"
                },
                evidence().as_ref(),
            );
        }
        Some("failed") if current_attempt || (!lease.applied && attempt.is_empty()) => {
            let evidence = evidence();
            lease.log("captureFailed", evidence.as_ref());
            let reason = if cfg!(target_os = "macos") {
                evidence
                    .and_then(|e| e.reason)
                    .unwrap_or(CaptureFailure::Capture)
            } else {
                CaptureFailure::Capture
            };
            fault_locked(&mut h, reason.code());
        }
        Some("revoked") => fault_locked(&mut h, "capture_revoked"),
        _ => {}
    }
    true
}

fn newer_attempt(next: &str, current: &str) -> bool {
    fn sequence(attempt: &str) -> Option<u64> {
        let (time, sequence) = attempt.split_once('-')?;
        // JS tickets contain a timestamp and monotonic document sequence.
        (attempt.len() <= 40
            && !time.is_empty()
            && time
                .bytes()
                .chain(sequence.bytes())
                .all(|b| b.is_ascii_digit()))
        .then(|| sequence.parse().ok())
        .flatten()
    }
    sequence(next).is_some_and(|next| next > sequence(current).unwrap_or(0))
}

// Serialize permission-probe registration against granting a hardware lease.
pub fn register_inventory_probe<T>(
    app: &AppHandle,
    register: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let state = app.state::<super::Devices>();
    let h = state.host.lock().map_err(|_| "audio bridge unavailable")?;
    if h.runtime.lease.is_some() || h.runtime.live.as_ref().is_some_and(|live| live.held) {
        return Err("請先放開 ESP32 PTT，等聽寫結束後再允許麥克風。".into());
    }
    register()
}
pub fn revoke_route(app: &AppHandle, finished: Option<(usize, usize)>) {
    let state = app.state::<super::Devices>();
    let retired = state.host.lock().ok().and_then(|mut h| {
        if finished.is_some_and(|(t, g)| {
            h.runtime
                .lease
                .as_ref()
                .is_none_or(|l| l.tab != t || l.generation != g)
        }) {
            return None;
        }
        let summary = h.bridge.lock().ok().and_then(|mut b| {
            b.close();
            diagnostics::enabled().then(|| b.diagnostic_summary())
        });
        h.runtime.lease.take().map(|lease| (lease, summary))
    });
    if let Some((mut l, summary)) = retired {
        l.log("revoked", summary);
        if let Some(w) = crate::get_tab_webview(app, l.tab) {
            let _ = w.eval(&format!(
                "if (location.origin === {}) window.__GPT_WRAPPER_MIC_ROUTE__?.revokeDictationLease({}, {});",
                serde_json::to_string(&l.origin.ascii_serialization()).unwrap(),
                serde_json::to_string(&l.route).unwrap(),
                serde_json::to_string(&crate::microphone_script_token()).unwrap()
            ));
        }
    }
}
pub fn fault(app: &AppHandle, reason: &'static str) {
    if let Ok(mut h) = app.state::<super::Devices>().host.lock() {
        fault_locked(&mut h, reason);
    }
}

fn fault_locked(h: &mut super::host::HostState, reason: &'static str) {
    if let Some(live) = h.runtime.live.as_ref().filter(|l| l.held) {
        h.interruption = Some(live.identity.device.clone());
    }
    h.runtime.invalidate += 1;
    h.runtime.cancelled = true;
    h.sessions.clear();
    h.runtime.route_error = Some(reason.into());
    let bridge = h.bridge.lock().ok().and_then(|mut b| {
        let summary = diagnostics::enabled().then(|| b.diagnostic_summary());
        b.close();
        summary
    });
    if diagnostics::enabled() {
        if let Some(lease) = &h.runtime.lease {
            diagnostics::log(
                "fault",
                json!({
                    "provider": lease.provider.id(), "tab": lease.tab, "generation": lease.generation,
                    "attempt": lease.attempt, "elapsedMs": lease.created.elapsed().as_millis(),
                    "reason": reason, "bridgeBeforeClose": bridge,
                }),
            );
        }
    }
}

pub fn send_allowed(app: &AppHandle, tab: usize, generation: usize) -> bool {
    let state = app.state::<super::Devices>();
    let Ok(h) = state.host.lock() else {
        return false;
    };
    !h.runtime.cancelled
        && h.runtime.lease.as_ref().is_some_and(|l| {
            l.tab == tab
                && l.generation == generation
                && l.audio_verified()
                && h.runtime
                    .live
                    .as_ref()
                    .is_some_and(|s| s.identity == l.identity && !s.suppress)
                && h.runtime.selected.as_ref() == Some(&l.identity.device)
                && h.sessions.get(&l.identity.device)
                    == Some(&(l.identity.dn.clone(), l.identity.hn.clone()))
                && super::workstation::ready()
                && h.bridge.lock().is_ok_and(|b| {
                    b.ready() && b.control_seen.elapsed() < std::time::Duration::from_secs(2)
                })
        })
}

pub fn tab_invalidated(app: &AppHandle, tab: usize) {
    let active = app
        .state::<super::Devices>()
        .host
        .lock()
        .is_ok_and(|h| h.runtime.lease.as_ref().is_some_and(|l| l.tab == tab));
    if active {
        fault(app, "target_tab_unavailable");
        revoke_route(app, None);
    }
}

// Accessed by host and callback without any WebView/engine lock dependency.
pub fn close_bridge(bridge: &Arc<Mutex<Bridge>>) {
    if let Ok(mut b) = bridge.lock() {
        b.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_requires_guarded_start_and_verified_route_without_dom_confirmation() {
        let mut lease = Lease {
            identity: Identity {
                device: "test".into(),
                pair_id: "pair".into(),
                dn: "d".into(),
                hn: "h".into(),
                press: 1,
            },
            tab: 1,
            generation: 1,
            route: "test".into(),
            applied: true,
            start_clicked: true,
            capture: true,
            attempt: "1-1".into(),
            origin: url::Url::parse("https://claude.ai").unwrap().origin(),
            provider: Provider::Claude,
            created: Instant::now(),
            diagnostic_count: 0,
        };
        assert!(lease.audio_verified());
        lease.capture = false;
        assert!(!lease.audio_verified());
        lease.capture = true;
        lease.start_clicked = false;
        assert!(!lease.audio_verified());
        lease.start_clicked = true;
        lease.applied = false;
        assert!(!lease.audio_verified());
    }

    #[test]
    fn capture_evidence_requires_exact_live_device_and_explicit_echo_cancellation_off() {
        let verified = json!({
            "exactIdMatch": true, "live": true, "muted": false,
            "supported": {"echoCancellation": true, "noiseSuppression": null, "autoGainControl": null},
            "requested": {"echoCancellation": false, "noiseSuppression": false, "autoGainControl": false},
            "settings": {"echoCancellation": false, "noiseSuppression": null, "autoGainControl": null},
        });
        let accepts = |value| {
            serde_json::from_value::<CaptureEvidence>(value).is_ok_and(|report| report.verified())
        };
        assert!(accepts(verified.clone()));
        for (path, value) in [
            ("/exactIdMatch", false.into()),
            ("/live", false.into()),
            ("/supported/echoCancellation", Value::Null),
            ("/requested/echoCancellation", true.into()),
            ("/settings/echoCancellation", Value::Null),
            ("/settings/echoCancellation", true.into()),
            ("/settings/noiseSuppression", true.into()),
            ("/settings/autoGainControl", true.into()),
        ] {
            let mut bad = verified.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(!accepts(bad), "{path}");
        }
        let mut raw_page_data = verified;
        raw_page_data["deviceId"] = "forbidden".into();
        assert!(!accepts(raw_page_data));
    }

    #[test]
    fn attempt_sequence_rejects_stale_duplicate_and_unsanitized_tickets() {
        assert!(newer_attempt("1000-1", ""));
        assert!(
            newer_attempt("900-3", "1000-2"),
            "document sequence survives clock changes"
        );
        assert!(!newer_attempt("1000-2", "900-3"));
        assert!(!newer_attempt("1001-3", "900-3"));
        assert!(!newer_attempt("raw-id-3", ""));
        assert!(!newer_attempt(
            "1000-99999999999999999999999999999999999999999",
            ""
        ));
    }
}
