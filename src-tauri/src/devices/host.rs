use super::transport::{RuntimePairing, RuntimeStep, Traffic};
use super::{
    audio::{AudioFormat, Bridge, Codec},
    control::{Controls, Frame, Kind},
    runtime::{self, Identity, Input, Live, Runtime},
    store::{PairState, Record, Transport},
    transport::{Endpoint, Mux},
    wire::*,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::AppHandle;

#[derive(Clone)]
pub struct Evidence {
    pub pair_id: String,
    pub dn: String,
    pub hn: String,
    pub phase: String,
    pub runtime_ready: bool,
    pub ble_generation: Option<u64>,
    pub transport: Transport,
    pub final_proof: Option<(String, String)>,
    pub seen: Instant,
}
#[derive(Default)]
pub struct HostState {
    pub interruption: Option<String>,
    pub retry: bool,
    pub records: Arc<HashMap<String, Record>>,
    pub evidence: HashMap<String, Evidence>,
    pub error: Option<String>,
    pub ready: bool,
    pub wifi_ready: bool,
    pub wifi_error: Option<String>,
    pub ble_error: Option<String>,
    pub ble_status: HashMap<String, String>,
    pub(super) ble_pairing: Option<RuntimePairing>,
    pub(super) ble_discovery_worker: Option<std::thread::Thread>,
    pub bridge: Arc<Mutex<Bridge>>,
    pub runtime: Runtime,
    pub sessions: HashMap<String, (String, String)>,
}
impl HostState {
    // The host holds one immutable view per receive cycle. Only settings
    // changes need to copy records while such a view is still in use.
    pub(super) fn records_mut(&mut self) -> &mut HashMap<String, Record> {
        Arc::make_mut(&mut self.records)
    }
}

#[derive(Default)]
struct RawWire {
    offered: bool,
    legacy: bool,
    baseline: Option<Frame>,
    sample_seq: u32,
}

impl RawWire {
    fn offer(&mut self, capability: &str, ready: bool) -> bool {
        match capability {
            "buttonEdges2" if ready && !self.legacy => self.offered = true,
            "buttonEdges1" if self.baseline.is_none() => {
                self.legacy = true;
                self.offered = false;
            }
            "submitSwitch1" => (),
            _ => return false,
        }
        true
    }

    // None rejects the frame; Some(false) accepts disposable evidence without an ACK.
    fn delivery(&mut self, frame: &Frame, raw: crate::raw_buttons::Evidence) -> Option<bool> {
        match frame.action.split(':').next()? {
            "BUTTON_BASELINE" if self.offered && raw.water == 0 => {
                let baseline = self.baseline.get_or_insert_with(|| frame.clone());
                (frame == baseline).then_some(true)
            }
            "BUTTON_EDGE"
                if self.legacy
                    || self
                        .baseline
                        .as_ref()
                        .is_some_and(|baseline| frame.seq > baseline.seq) =>
            {
                Some(true)
            }
            "BUTTON_STATE" if self.legacy => Some(true),
            "BUTTON_SAMPLE"
                if self.baseline.as_ref().is_some_and(|baseline| {
                    frame.seq > baseline.seq && frame.seq > self.sample_seq
                }) =>
            {
                self.sample_seq = frame.seq;
                Some(false)
            }
            _ => None,
        }
    }
}

struct Peer {
    record: Record,
    endpoint: Endpoint,
    dn: String,
    hn: String,
    authenticated: bool,
    phase: String,
    runtime_ready: bool,
    reported_online: bool,
    final_proof: Option<(String, String)>,
    seq: u32,
    last_state: Instant,
    last_g: Instant,
    hseq: u32,
    began: Instant,
    controls: Controls,
    // Dropping the peer or revoking Wi-Fi-only control invalidates queued UI work.
    switch_tab_session: Option<Arc<()>>,
    raw_capable: bool,
    raw_wire: RawWire,
    stats: ProtocolStats,
    protocol_fault: Option<&'static str>,
    raw_barrier: u32,
    raw_permission: Option<Instant>,
    raw_grants: VecDeque<(String, Instant, bool)>,
    provider_gesture: Option<Arc<()>>,
    provider_epoch: Option<u64>,
    pending_ptt: Option<(u32, Instant, u64)>,
    raw_ptt_proof: Option<(crate::raw_buttons::Context, Instant)>,
    raw: crate::raw_buttons::Stream,
    codec: Option<Codec>,
    invalid_frames: u64,
    bad_tags: u64,
}
struct ProtocolStats {
    at: Instant,
    rx: [u64; 4],
    tx: [u64; 4],
    grant_ack: Option<Instant>,
    ack_max: Duration,
}

impl ProtocolStats {
    fn new() -> Self {
        Self {
            at: Instant::now(),
            rx: [0; 4],
            tx: [0; 4],
            grant_ack: None,
            ack_max: Duration::ZERO,
        }
    }
}

impl Peer {
    fn protocol_mode(&self) -> &'static str {
        if self.raw_wire.baseline.is_some() {
            "optimized"
        } else if self.raw_wire.legacy {
            "legacy"
        } else if self.raw_wire.offered {
            "offered"
        } else {
            "unnegotiated"
        }
    }

    fn send(&mut self, control: &Mux, packet: &str) -> bool {
        if control
            .send_to(packet.as_bytes(), self.endpoint.clone())
            .is_err()
        {
            return false;
        }
        if self.endpoint.transport() == Transport::Wifi {
            self.stats.tx[Traffic::of(packet.as_bytes()) as usize] += 1;
        }
        true
    }

    fn log_protocol_stats(&mut self) {
        if !self.authenticated || self.stats.at.elapsed() < Duration::from_secs(10) {
            return;
        }
        eprintln!("[esp32-receiver] protocol_stats mode={} transport={:?} elapsed_ms={} tx_udp={:?} rx={:?} state_age_ms={} grant_ack_age_ms={:?} grant_ack_max_ms={}",
            self.protocol_mode(), self.endpoint.transport(), self.stats.at.elapsed().as_millis(),
            self.stats.tx, self.stats.rx, self.last_state.elapsed().as_millis(),
            self.stats.grant_ack.map(|ack| ack.elapsed().as_millis()), self.stats.ack_max.as_millis());
        let grant_ack = self.stats.grant_ack;
        self.stats = ProtocolStats::new();
        self.stats.grant_ack = grant_ack;
    }

    // The live record, not the snapshot from discovery, determines whether
    // this is a runtime session. BLE+Wi-Fi is expected during provisioning.
    fn observe_ble_online(&mut self, records: &HashMap<String, Record>) {
        self.runtime_ready = false;
        self.clear_raw_work();
        self.raw.cancel();
        self.raw_permission = None;
        self.raw_grants.clear();
        if records.get(&self.record.device).is_some_and(|r| {
            r.pair_id == self.record.pair_id
                && r.key == self.record.key
                && r.state == PairState::Paired
        }) {
            self.raw.desynchronized = self.raw_capable;
        }
    }

    fn submit_permission(&self, now: Instant) -> bool {
        self.raw_permission
            .is_some_and(|sent| now.saturating_duration_since(sent) < crate::raw_buttons::DELIVERY)
    }

    fn clear_raw_work(&mut self) {
        self.switch_tab_session = None;
        self.provider_gesture = None;
        self.provider_epoch = None;
        self.pending_ptt = None;
        self.raw_ptt_proof = None;
    }

    fn release_raw_ptt(&mut self, now: Instant, allowed: bool) -> Option<Frame> {
        let (press, started, generation) = self.pending_ptt?;
        if !allowed
            || generation != self.raw.generation
            || now.saturating_duration_since(started) >= crate::raw_buttons::DELIVERY
        {
            self.pending_ptt = None;
            return None;
        }
        let (proof, received) = self.raw_ptt_proof?;
        let latest = self.controls.latest.as_ref()?;
        if proof.press != press
            || proof.seq < latest.segment
            || proof.seq < latest.combo
            || now.saturating_duration_since(received) >= crate::raw_buttons::DELIVERY
            || self.controls.active != press
            || latest.mode != "TALK"
            || !latest.ptt
            || latest.submit
        {
            return None;
        }
        self.pending_ptt = None;
        Some(latest.clone())
    }

    fn apply_raw(
        &mut self,
        frame: &Frame,
        raw: crate::raw_buttons::Evidence,
        now: Instant,
        received: Instant,
        allowed: bool,
    ) -> crate::raw_buttons::Decision {
        let generation = self.raw.generation;
        let decision = self.raw.input_context(
            raw,
            crate::raw_buttons::Context {
                seq: frame.seq,
                press: frame.press,
                talking: frame.mode == "TALK" && frame.ptt && !frame.submit,
            },
            now,
            received,
            allowed,
        );
        if generation != self.raw.generation {
            self.clear_raw_work();
        }
        if let Some(seq) = decision
            .ordinary_barrier
            .filter(|seq| *seq > self.raw_barrier)
        {
            self.raw_barrier = seq;
            self.switch_tab_session = None;
        }
        if decision.triple {
            self.pending_ptt = None;
            self.switch_tab_session = None;
        }
        if decision.latest.is_some() {
            self.raw_ptt_proof = decision.ptt_ready;
        }
        decision
    }

    fn defer_raw_ptt(&mut self, frame: &Frame, now: Instant) {
        if !self.raw.triple_pending() {
            self.pending_ptt = Some((frame.press, now, self.raw.generation));
        }
    }

    fn dispatch_runtime(
        &self,
        app: &AppHandle,
        shared: &Arc<Mutex<HostState>>,
        frame: &Frame,
        kind: Kind,
        authorization: (u64, u64),
    ) -> Result<(), String> {
        let identity = Identity {
            device: self.record.device.clone(),
            pair_id: self.record.pair_id.clone(),
            dn: self.dn.clone(),
            hn: self.hn.clone(),
            press: frame.press,
        };
        let mut h = shared.lock().map_err(|_| "host_lock")?;
        if kind == Kind::Down {
            h.runtime.cancelled = false;
            h.runtime.cancelled_press = None;
            h.runtime.route_error = None;
            h.runtime.live = Some(Live {
                identity: identity.clone(),
                segment: frame.segment,
                held: true,
                paused: false,
                suppress: frame.suppress,
            });
        }
        let mut event_identity = identity;
        if let Some(l) = h.runtime.live.as_mut() {
            if l.identity == event_identity
                || (!self.raw_capable && l.identity.device == self.record.device)
                || (kind == Kind::Cancel
                    && l.identity.device == self.record.device
                    && l.identity.dn == self.dn
                    && l.identity.hn == self.hn)
            {
                event_identity = l.identity.clone();
                l.suppress |= frame.suppress;
                l.segment = frame.segment;
                if matches!(kind, Kind::Up | Kind::FinishNoSend | Kind::Cancel) {
                    l.held = false;
                }
                l.paused = frame.mode == "COMBO";
            }
        }
        if kind != Kind::Submit {
            runtime::close_bridge(&h.bridge);
        }
        drop(h);
        runtime::dispatch(
            app,
            Input {
                identity: event_identity,
                seq: frame.seq,
                segment: frame.segment,
                kind,
                suppress: frame.suppress,
                raw_authorization: self.raw_capable.then_some(authorization),
            },
        );
        Ok(())
    }

    fn runtime_allowed(&self, records: &HashMap<String, Record>) -> bool {
        self.authenticated
            && self.runtime_ready
            && self.endpoint.transport() == self.record.transport
            && matches!(self.phase.as_str(), "FINALIZED" | "PAIRED")
            && records.get(&self.record.device).is_some_and(|r| {
                r.state == PairState::Paired
                    && r.transport == self.record.transport
                    && r.pair_id == self.record.pair_id
                    && r.key == self.record.key
            })
    }

    fn apply_controls(
        &mut self,
        frame: &Frame,
        runtime_allowed: bool,
        unlocked: bool,
        selected: Option<&str>,
        audio_ready: bool,
    ) -> Vec<Kind> {
        if self.raw_capable
            && (frame.tab_transport()
                || matches!(
                    frame.action.as_str(),
                    "SUBMIT" | "SUBMIT_PRESS" | "SUBMIT_TAP"
                ))
        {
            return vec![];
        }
        let allowed = runtime_allowed && unlocked && selected == Some(self.record.device.as_str());
        self.controls.apply(frame, allowed && audio_ready, allowed)
    }
}

struct SwitchTabDispatch {
    device: String,
    pair_id: String,
    session: Weak<()>,
    revision: u64,
    os_generation: u64,
}
impl SwitchTabDispatch {
    fn allowed(&self, h: &HostState, unlocked: bool, os_generation: u64) -> bool {
        unlocked
            && os_generation == self.os_generation
            && self.session.strong_count() != 0
            && h.ready
            && h.runtime.invalidate == self.revision
            && h.runtime.selected.as_deref() == Some(self.device.as_str())
            && h.records.get(&self.device).is_some_and(|record| {
                record.state == PairState::Paired && record.pair_id == self.pair_id
            })
            && !h.runtime.live.as_ref().is_some_and(|live| live.held)
    }

    fn dispatch_raw(
        self,
        app: &AppHandle,
        shared: &Arc<Mutex<HostState>>,
        action: crate::raw_buttons::Action,
        input: Input,
        provider: Option<(u64, Instant)>,
    ) {
        let shared = Arc::clone(shared);
        let validator: crate::switch_tabs_gesture::Validator = Arc::new(move || {
            shared.lock().is_ok_and(|h| {
                self.allowed(
                    &h,
                    super::workstation::ready(),
                    super::workstation::generation(),
                )
            })
        });
        if action == crate::raw_buttons::Action::Submit {
            runtime::dispatch_guarded(app, input, Some(validator));
            return;
        }
        let target = app.clone();
        let _ = app.run_on_main_thread(move || {
            if !validator() {
                return;
            }
            use crate::raw_buttons::Action;
            match action {
                Action::Cycle | Action::Create => {
                    crate::switch_tabs_gesture::perform_device(&target, action == Action::Create)
                }
                Action::Close | Action::Hide => {
                    let desktop = if action == Action::Close {
                        crate::DesktopAction::CloseTab
                    } else {
                        crate::DesktopAction::HideToTray
                    };
                    if let Err(error) = crate::perform_desktop_action(&target, desktop) {
                        eprintln!("[gpt-wrapper] raw button action failed: {error}");
                    }
                }
                Action::Submit => unreachable!(),
                Action::ToggleProvider => {
                    if let Some((epoch, _)) =
                        provider.filter(|(_, expires)| Instant::now() < *expires)
                    {
                        if let Err(error) = crate::toggle_device_provider(&target, epoch) {
                            eprintln!("[gpt-wrapper] provider button action failed: {error}");
                        }
                    }
                }
            }
        });
    }

    fn dispatch_tab(
        self,
        app: &AppHandle,
        shared: &Arc<Mutex<HostState>>,
        source: crate::tab_combo_gesture::Source,
        edge: crate::tab_combo_gesture::Edge,
        elapsed: u32,
    ) {
        let shared = Arc::clone(shared);
        let validator: crate::switch_tabs_gesture::Validator = Arc::new(move || {
            shared.lock().is_ok_and(|h| {
                self.allowed(
                    &h,
                    super::workstation::ready(),
                    super::workstation::generation(),
                )
            })
        });
        crate::tab_combo_gesture::input(app, source, edge, elapsed, validator);
    }

    fn dispatch(
        self,
        app: &AppHandle,
        shared: &Arc<Mutex<HostState>>,
        source: crate::switch_tabs_gesture::Source,
        edge: crate::switch_tabs_gesture::Edge,
    ) {
        let shared = Arc::clone(shared);
        let validator: crate::switch_tabs_gesture::Validator = Arc::new(move || {
            shared.lock().is_ok_and(|h| {
                self.allowed(
                    &h,
                    super::workstation::ready(),
                    super::workstation::generation(),
                )
            })
        });
        crate::switch_tabs_gesture::input(app, source, edge, Some(validator));
    }
}

pub fn start(shared: Arc<Mutex<HostState>>, stop: Arc<AtomicBool>, app: AppHandle) {
    thread::spawn(move || {
        let mut delay = 5;
        let mut failures = 0;
        while !stop.load(Ordering::SeqCst) {
            let began = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&shared, &stop, &app)
            }))
            .unwrap_or_else(|_| {
                // A panic while holding a mutex must not permanently disable Retry.
                // Recover only after discarding all transient authorization and audio.
                let mut h = shared.lock().unwrap_or_else(|p| p.into_inner());
                h.ready = false;
                h.runtime.cancelled = true;
                h.runtime.invalidate += 1;
                h.sessions.clear();
                h.evidence.clear();
                let mut b = h.bridge.lock().unwrap_or_else(|p| p.into_inner());
                b.close();
                b.status = "Unavailable: receiver_panicked; recheck audio".into();
                drop(b);
                h.bridge.clear_poison();
                drop(h);
                shared.clear_poison();
                Err("worker_failed".into())
            });
            cancel(&shared, &app, !stop.load(Ordering::SeqCst));
            if let Ok(mut s) = shared.lock() {
                s.ready = false;
                s.evidence.clear();
                s.error = result.err();
            }
            if began.elapsed() > Duration::from_secs(10) {
                delay = 5;
                failures = 0;
            }
            failures += 1;
            let manual = failures >= 3;
            if manual {
                eprintln!("[esp32-receiver] automatic retries paused after three failures; retry in Devices");
                if let Ok(mut h) = shared.lock() {
                    let reason = h.error.as_deref().unwrap_or("worker_failed");
                    h.error = Some(format!(
                        "Receiver Error: {reason}; automatic retries paused, retry manually"
                    ));
                }
            }
            let mut ticks = 0;
            loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
                if shared
                    .lock()
                    .is_ok_and(|mut h| std::mem::take(&mut h.retry))
                {
                    failures = 0;
                    delay = 5;
                    break;
                }
                ticks += 1;
                if !manual && ticks >= delay * 10 {
                    break;
                }
            }
            delay = (delay + 5).min(30);
        }
    });
}
fn run(
    shared: &Arc<Mutex<HostState>>,
    stop: &Arc<AtomicBool>,
    app: &AppHandle,
) -> Result<(), String> {
    let mut control = Mux::new(shared.clone(), stop.clone());
    shared.lock().map_err(|_| "host_lock")?.ready = true;
    let mut peers = HashMap::<String, Peer>::new();
    let mut buf = [0; 2049];
    let mut revision = shared.lock().map_err(|_| "host_lock")?.runtime.invalidate;
    let mut selected = shared
        .lock()
        .map_err(|_| "host_lock")?
        .runtime
        .selected
        .clone();
    let mut os_generation = super::workstation::generation();
    let mut was_unlocked = super::workstation::ready();
    let mut was_audio = shared
        .lock()
        .map_err(|_| "host_lock")?
        .bridge
        .lock()
        .map_err(|_| "audio_lock")?
        .ready();
    while !stop.load(Ordering::SeqCst) {
        if shared
            .lock()
            .is_ok_and(|mut h| std::mem::take(&mut h.retry))
        {
            control.retry(shared);
        }
        let current_os_generation = super::workstation::generation();
        let unlocked = super::workstation::ready();
        let (changed, audio_ready) = {
            let h = shared.lock().map_err(|_| "host_lock")?;
            let ready = h.bridge.lock().map_err(|_| "audio_lock")?.ready();
            (
                current_os_generation != os_generation
                    || h.runtime.invalidate != revision
                    || h.runtime.selected != selected
                    || (was_unlocked && !unlocked)
                    || (was_audio && !ready)
                    || h.bridge.lock().is_ok_and(|b| b.audio_stalled()),
                ready,
            )
        };
        if changed {
            if let Ok(h) = shared.lock() {
                eprintln!("[esp32-receiver] invalidate os={} revision={} selection={} locked={} audio_lost={} audio_stalled={} route_fault={}",
                    current_os_generation != os_generation,
                    h.runtime.invalidate != revision, h.runtime.selected != selected,
                    was_unlocked && !unlocked, was_audio && !audio_ready,
                    h.bridge.lock().is_ok_and(|b| b.audio_stalled()),
                    h.runtime.route_error.as_deref().unwrap_or("none"));
            }
            if let Ok(mut h) = shared.lock() {
                let stalled = h.bridge.lock().is_ok_and(|b| b.audio_stalled());
                if stalled {
                    h.runtime.route_error =
                        Some("audio_stalled: release PTT and retry; check device/PDM/LAN".into());
                }
            }
            revoke_permissions(&control, &mut peers);
            crate::switch_tabs_gesture::cancel_device(app);
            crate::tab_combo_gesture::cancel_all(app);
            let notify = current_os_generation != os_generation
                || (was_unlocked && !unlocked)
                || (was_audio && !audio_ready)
                || shared.lock().is_ok_and(|h| h.runtime.route_error.is_some());
            cancel(shared, app, notify);
            peers.clear();
            let h = shared.lock().map_err(|_| "host_lock")?;
            revision = h.runtime.invalidate;
            selected = h.runtime.selected.clone();
        }
        os_generation = current_os_generation;
        was_unlocked = unlocked;
        was_audio = audio_ready;
        let records = shared.lock().map_err(|_| "host_lock")?.records.clone();
        for peer in peers.values_mut() {
            let generation = peer.raw.generation;
            peer.raw.tick(Instant::now());
            if generation != peer.raw.generation {
                peer.clear_raw_work();
            }
            if peer.raw_capable
                && !peer.submit_permission(Instant::now())
                && peer.raw_permission.take().is_some()
            {
                peer.raw.cancel();
                peer.clear_raw_work();
                if peer.raw_wire.baseline.is_some() {
                    peer.protocol_fault = Some("grant_ack_timeout");
                }
            }
            if peer
                .pending_ptt
                .is_some_and(|(_, at, _)| at.elapsed() >= crate::raw_buttons::DELIVERY)
            {
                peer.pending_ptt = None;
            }
            if peer.controls.expire_tab(Instant::now()) {
                peer.switch_tab_session = None;
                crate::tab_combo_gesture::cancel_all(app);
            }
        }
        let active_before = shared
            .lock()
            .map_err(|_| "host_lock")?
            .runtime
            .live
            .as_ref()
            .map(|s| s.identity.device.clone());
        let mut expired_switch_peer = false;
        peers.retain(|id, p| {
            p.log_protocol_stats();
            let record_matches = records
                .get(id)
                .is_some_and(|r| r.pair_id == p.record.pair_id && r.key == p.record.key && r.transport==p.record.transport);
            let transport_active = control.active(&p.endpoint);
            let state_expired = p.last_state.elapsed() >= Duration::from_secs(if p.authenticated { 2 } else { 3 });
            let reason = if let Some(fault) = p.protocol_fault { fault }
                else if !record_matches { "record_changed" }
                else if !transport_active { "transport_inactive" }
                else if p.raw.desynchronized { "raw_desynchronized" }
                else if state_expired { "state_freshness" }
                else if p.began.elapsed() >= Duration::from_secs(86400) { "session_age" }
                else { "" };
            let keep = reason.is_empty();
            if !keep {
                expired_switch_peer |= p.switch_tab_session.is_some();
                eprintln!("[esp32-receiver] peer_expired reason={reason} mode={} active={transport_active} stale_state={state_expired} raw_desynchronized={} record_changed={} authenticated={} control_age_ms={} session_age_ms={} seq={} invalid_frames={} bad_tags={}",
                    p.protocol_mode(), p.raw.desynchronized, !record_matches, p.authenticated, p.last_state.elapsed().as_millis(),
                    p.began.elapsed().as_millis(), p.seq, p.invalid_frames, p.bad_tags);
            }
            if !keep {
                if let Endpoint::Ble { device, generation } = &p.endpoint {
                    if let Ok(mut h) = shared.lock() {
                        if let Some(d) = h.ble_pairing.as_mut().filter(|d| d.device == *device && d.generation == *generation) {
                            d.error("ble_runtime_peer_expired");
                        }
                    }
                }
                control.close_with_reason(&p.endpoint, reason);
            }
            keep
        });
        if expired_switch_peer {
            crate::switch_tabs_gesture::cancel_device(app);
            crate::tab_combo_gesture::cancel_all(app);
        }
        if active_before
            .as_ref()
            .is_some_and(|id| !peers.contains_key(id))
        {
            cancel(shared, app, true);
        }
        shared
            .lock()
            .map_err(|_| "host_lock")?
            .sessions
            .retain(|id, nonces| {
                peers
                    .get(id)
                    .is_some_and(|p| p.dn == nonces.0 && p.hn == nonces.1)
            });
        for _ in 0..64 {
            let (n, source, received) = match control.recv_from(&mut buf) {
                Ok(x) => x,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    control.disable_wifi(shared, "receiver_failed");
                    break;
                }
            };
            if n > 512 {
                continue;
            }
            let packet = match std::str::from_utf8(&buf[..n]) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let f: Vec<_> = packet.split('|').collect();
            if f.len() == 4 && f[0] == "P6" && f[1] == "B" {
                let Some(record) = records.get(f[2]) else {
                    continue;
                };
                if unhex(f[3], 8).is_err()
                    || record.state == PairState::Quarantined
                    || record.transport != source.transport()
                {
                    continue;
                }
                // An untrusted beacon cannot replace any active or in-flight peer.
                if !peers.contains_key(f[2]) {
                    peers.insert(
                        f[2].into(),
                        Peer {
                            record: record.clone(),
                            endpoint: source.clone(),
                            dn: f[3].into(),
                            hn: hex(&random::<8>()),
                            authenticated: false,
                            phase: String::new(),
                            runtime_ready: false,
                            reported_online: false,
                            final_proof: None,
                            seq: 0,
                            last_state: Instant::now(),
                            last_g: Instant::now(),
                            hseq: 0,
                            began: Instant::now(),
                            controls: Controls::default(),
                            switch_tab_session: None,
                            raw_capable: false,
                            raw_wire: RawWire::default(),
                            stats: ProtocolStats::new(),
                            protocol_fault: None,
                            raw_barrier: 0,
                            raw_permission: None,
                            raw_grants: VecDeque::new(),
                            provider_gesture: None,
                            provider_epoch: None,
                            pending_ptt: None,
                            raw_ptt_proof: None,
                            raw: crate::raw_buttons::Stream::default(),
                            codec: None,
                            invalid_frames: 0,
                            bad_tags: 0,
                        },
                    );
                }
                if let Some(p) = peers
                    .get(f[2])
                    .filter(|p| p.endpoint == source && p.dn == f[3] && !p.authenticated)
                {
                    let _ = control.send_to(
                        sign(
                            &p.record.key,
                            &format!("P6|H|{}|{}|{}", p.record.device, p.dn, p.hn),
                        )
                        .as_bytes(),
                        source.clone(),
                    );
                }
                continue;
            }
            if f.len() < 6 {
                continue;
            }
            let Some(p) = peers.get_mut(f[2]) else {
                continue;
            };
            if source != p.endpoint || f[3] != p.dn || f[4] != p.hn {
                continue;
            }
            let Some(fields) = verified(&p.record.key, packet) else {
                p.bad_tags = p.bad_tags.saturating_add(1);
                continue;
            };
            p.stats.rx[Traffic::of(&buf[..n]) as usize] += 1;
            match (fields[0], fields[1], fields.len()) {
                ("P6", "P", 5) => {
                    if !p.authenticated {
                        let key =
                            zeroize::Zeroizing::new(if p.record.transport == Transport::Ble {
                                super::transport::ble_key(&p.record)
                            } else {
                                p.record.key.clone()
                            });
                        p.codec = Codec::new(&key, &p.record.device, &p.dn, &p.hn);
                    }
                    if !p.authenticated {
                        control.host_step(shared, &source, RuntimeStep::Authenticated);
                    }
                    p.authenticated = true;
                    let _ = control.send_to(
                        sign(
                            &p.record.key,
                            &format!("P6|A|{}|{}|{}", p.record.device, p.dn, p.hn),
                        )
                        .as_bytes(),
                        source.clone(),
                    );
                }
                ("P6", "O", 6) if p.authenticated => {
                    if (p.record.transport == Transport::Wifi && fields[5] == "W")
                        || (p.record.transport == Transport::Ble && fields[5] == "L")
                    {
                        p.runtime_ready = true;
                    } else if p.record.transport == Transport::Wifi && fields[5] == "B" {
                        p.observe_ble_online(&records);
                        let mut h = shared.lock().map_err(|_| "host_lock")?;
                        if h.runtime
                            .live
                            .as_ref()
                            .is_some_and(|l| l.identity.device == p.record.device)
                        {
                            h.runtime.invalidate += 1;
                            h.runtime.cancelled = true;
                            h.sessions.clear();
                            runtime::close_bridge(&h.bridge);
                        }
                    } else {
                        continue;
                    }
                }
                ("X1", "V", 11) if p.authenticated => {
                    if fields[5] != p.record.pair_id
                        || fields[6] != "1"
                        || fields[7] != "1"
                        || fields[8]
                            != if p.record.transport == Transport::Wifi {
                                "3335"
                            } else {
                                "ble1"
                            }
                        || fields[9]
                            != if p.record.transport == Transport::Wifi {
                                "3333"
                            } else {
                                "runtime"
                            }
                        || !matches!(
                            fields[10],
                            "CANDIDATE" | "PREPARED" | "WAIT_FINAL" | "FINALIZED" | "PAIRED"
                        )
                    {
                        p.phase.clear();
                        p.clear_raw_work();
                        p.raw.cancel();
                        p.raw.desynchronized = p.raw_capable;
                        let mut h = shared.lock().map_err(|_| "host_lock")?;
                        if h.runtime.selected.as_deref() == Some(&p.record.device) {
                            h.runtime.route_error=Some("E21: incompatible app/firmware protocol; update the incompatible endpoint".into());
                            h.runtime.invalidate += 1;
                            h.runtime.cancelled = true;
                            h.sessions.clear();
                            runtime::close_bridge(&h.bridge);
                        }
                        continue;
                    }
                    if p.record.state == PairState::Paired
                        && !matches!(fields[10], "PAIRED" | "FINALIZED")
                    {
                        continue;
                    }
                    if p.phase != fields[10] {
                        control.host_step(shared, &source, RuntimeStep::Version);
                    }
                    p.phase = fields[10].into();
                    let mut echo = fields.clone();
                    echo[1] = "R";
                    p.send(&control, &sign(&p.record.key, &echo.join("|")));
                }
                ("X1", "F", 8)
                    if p.authenticated
                        && p.record.transport == Transport::Ble
                        && fields[5] == p.record.pair_id
                        && unhex(fields[6], 8).is_ok()
                        && unhex(fields[7], 8).is_ok() =>
                {
                    if p.final_proof.is_none() {
                        control.host_step(shared, &source, RuntimeStep::FinalProof);
                    }
                    p.final_proof = Some((fields[6].into(), fields[7].into()));
                }
                // Capability proof is session-bound and authenticated. It grants no
                // permission and cannot extend a control/audio lease. New firmware
                // waits for this proof before emitting any Submit/Switch edges.
                ("X1", "T", 6)
                    if p.authenticated
                        && !p.phase.is_empty()
                        && matches!(
                            fields[5],
                            "submitSwitch1" | "buttonEdges1" | "buttonEdges2"
                        ) =>
                {
                    // U2 confirms runtime readiness and the live, durable PAIRED record.
                    // For a BLE FINALIZED session it also confirms receipt of this session's proof.
                    let ready = p.runtime_allowed(&records)
                        && (p.record.transport != Transport::Ble
                            || p.phase != "FINALIZED"
                            || p.final_proof.is_some());
                    let previous = p.protocol_mode();
                    if !p.raw_wire.offer(fields[5], ready) {
                        continue;
                    }
                    if p.raw_wire.legacy && previous != p.protocol_mode() {
                        eprintln!(
                            "[esp32-receiver] negotiated mode=legacy transport={:?}",
                            p.endpoint.transport()
                        );
                    }
                    if fields[5] != "submitSwitch1" && !p.raw_capable {
                        p.raw_capable = true;
                        p.controls.select_raw_buttons();
                        p.switch_tab_session = None;
                        crate::switch_tabs_gesture::cancel_device(app);
                        crate::tab_combo_gesture::cancel_all(app);
                    }
                    let mut echo = fields.clone();
                    echo[1] = "U";
                    p.send(&control, &sign(&p.record.key, &echo.join("|")));
                }
                ("X1", "K", 12) if p.authenticated => {
                    let acknowledged = fields[2..].join("|");
                    if let Some(index) = p
                        .raw_grants
                        .iter()
                        .position(|(grant, _, _)| *grant == acknowledged)
                    {
                        let (_, at, allowed) = p.raw_grants[index];
                        p.stats.grant_ack = Some(received);
                        let sent = if p.record.transport == Transport::Ble {
                            fields[5]
                                .parse()
                                .ok()
                                .and_then(|seq| control.grant_sent_at(&p.endpoint, seq))
                        } else {
                            Some(at)
                        };
                        if let Some(rtt) =
                            sent.and_then(|sent| received.checked_duration_since(sent))
                        {
                            p.stats.ack_max = p.stats.ack_max.max(rtt);
                        }
                        p.raw_grants.drain(..=index);
                        if allowed && at.elapsed() < crate::raw_buttons::DELIVERY {
                            p.raw_permission = Some(at);
                        } else {
                            p.raw_permission = None;
                            p.raw.cancel();
                            p.clear_raw_work();
                        }
                    }
                }
                ("X1", "E", 14) if p.authenticated && !p.phase.is_empty() => {
                    let Some(frame) = Frame::parse(&fields) else {
                        p.invalid_frames = p.invalid_frames.saturating_add(1);
                        continue;
                    };
                    let runtime_allowed = p.runtime_allowed(&records);
                    if !runtime_allowed && !frame.idle_management() {
                        continue;
                    }
                    if p.raw_capable
                        && frame.raw_event().is_none()
                        && (frame.tab_transport()
                            || matches!(
                                frame.action.as_str(),
                                "SUBMIT" | "SUBMIT_PRESS" | "SUBMIT_TAP"
                            ))
                    {
                        continue;
                    }
                    let raw_event = frame.raw_event();
                    let ack_required = if let Some(raw) = raw_event {
                        let previous = p.protocol_mode();
                        let Some(required) = p.raw_wire.delivery(&frame, raw) else {
                            continue;
                        };
                        if previous != p.protocol_mode() {
                            eprintln!(
                                "[esp32-receiver] negotiated mode={} transport={:?}",
                                p.protocol_mode(),
                                p.endpoint.transport()
                            );
                        }
                        required
                    } else {
                        true
                    };
                    if ack_required {
                        let mut echo = fields.clone();
                        echo[1] = "A";
                        p.send(&control, &sign(&p.record.key, &echo.join("|")));
                    }
                    // Switch edges participate in replay but never extend audio
                    // state freshness or the PTT control lease.
                    let switch_tab = frame.tab_transport();
                    if !switch_tab && frame.seq > p.seq {
                        if p.seq == 0 && frame.idle_management() {
                            control.host_step(shared, &source, RuntimeStep::IdleState);
                        }
                        p.seq = frame.seq;
                        p.last_state = received;
                        if frame.mode == "RESETTING" {
                            p.raw.cancel();
                            p.clear_raw_work();
                            p.raw_permission = None;
                            p.raw_grants.clear();
                            p.raw_barrier = frame.seq;
                            p.raw.desynchronized = p.raw_capable;
                        }
                    }
                    if let Some(raw) = raw_event {
                        if !p.raw_capable {
                            continue;
                        }
                        if ack_required && !p.controls.replay.accept(u64::from(frame.seq)) {
                            continue;
                        }
                        let allowed = runtime_allowed
                            && unlocked
                            && frame.mode != "RESETTING"
                            && p.submit_permission(Instant::now())
                            && selected.as_deref() == Some(p.record.device.as_str());
                        let generation = p.raw.generation;
                        let decision = p.apply_raw(&frame, raw, Instant::now(), received, allowed);
                        // Cancellation anywhere in a repaired batch invalidates its UI work.
                        if generation == p.raw.generation {
                            if decision.last_begin.is_some() {
                                p.provider_gesture = None;
                                p.provider_epoch = crate::provider_epoch(app);
                            }
                            if let Some(ready) =
                                p.release_raw_ptt(Instant::now(), allowed && audio_ready)
                            {
                                p.dispatch_runtime(
                                    app,
                                    shared,
                                    &ready,
                                    Kind::Down,
                                    (revision, os_generation),
                                )?;
                            }
                            for (action, context) in decision.actions {
                                let (provider, session) = if action
                                    == crate::raw_buttons::Action::ToggleProvider
                                {
                                    if decision.last_begin.is_some_and(|seq| seq > context.seq) {
                                        continue;
                                    }
                                    let Some((epoch, grant)) =
                                        p.provider_epoch.zip(p.raw_permission)
                                    else {
                                        continue;
                                    };
                                    let token = p.provider_gesture.insert(Arc::new(()));
                                    (
                                        Some((epoch, grant + crate::raw_buttons::DELIVERY)),
                                        Arc::downgrade(token),
                                    )
                                } else {
                                    if context.seq <= p.raw_barrier {
                                        continue;
                                    }
                                    let token =
                                        p.switch_tab_session.get_or_insert_with(|| Arc::new(()));
                                    (None, Arc::downgrade(token))
                                };
                                SwitchTabDispatch {
                                    device: p.record.device.clone(),
                                    pair_id: p.record.pair_id.clone(),
                                    session,
                                    revision,
                                    os_generation,
                                }
                                .dispatch_raw(
                                    app,
                                    shared,
                                    action,
                                    Input {
                                        identity: Identity {
                                            device: p.record.device.clone(),
                                            pair_id: p.record.pair_id.clone(),
                                            dn: p.dn.clone(),
                                            hn: p.hn.clone(),
                                            press: context.press,
                                        },
                                        seq: context.seq,
                                        segment: frame.segment,
                                        kind: Kind::Submit,
                                        suppress: false,
                                        raw_authorization: Some((revision, os_generation)),
                                    },
                                    provider,
                                );
                            }
                        }
                        continue;
                    }
                    if p.raw_capable {
                        // Raw sessions never enter either legacy gesture timer.
                        if frame.tab_transport()
                            || matches!(
                                frame.action.as_str(),
                                "SUBMIT" | "SUBMIT_PRESS" | "SUBMIT_TAP"
                            )
                        {
                            continue;
                        }
                    }
                    let kinds = p.apply_controls(
                        &frame,
                        runtime_allowed,
                        unlocked,
                        selected.as_deref(),
                        audio_ready,
                    );
                    if p.raw_capable
                        && p.controls
                            .latest
                            .as_ref()
                            .is_some_and(|latest| latest.seq == frame.seq)
                        && frame.seq > p.raw_barrier
                        && (frame.ptt
                            || matches!(frame.mode.as_str(), "TALK" | "COMBO" | "RESETTING"))
                    {
                        p.raw_barrier = frame.seq;
                        p.switch_tab_session = None;
                    }
                    if runtime_allowed && !switch_tab {
                        shared
                            .lock()
                            .map_err(|_| "host_lock")?
                            .sessions
                            .insert(p.record.device.clone(), (p.dn.clone(), p.hn.clone()));
                    }
                    for kind in kinds {
                        if matches!(
                            kind,
                            Kind::TabDown | Kind::TabUp | Kind::TabHold | Kind::TabCancel
                        ) {
                            if kind == Kind::TabCancel {
                                p.switch_tab_session = None;
                                crate::tab_combo_gesture::cancel_all(app);
                                continue;
                            }
                            let event = frame.tab_event().expect("validated tab event");
                            if kind == Kind::TabDown {
                                p.switch_tab_session.get_or_insert_with(|| Arc::new(()));
                            }
                            if let Some(session) = p.switch_tab_session.as_ref() {
                                SwitchTabDispatch {
                                    device: p.record.device.clone(),
                                    pair_id: p.record.pair_id.clone(),
                                    session: Arc::downgrade(session),
                                    revision,
                                    os_generation,
                                }
                                .dispatch_tab(
                                    app,
                                    shared,
                                    crate::tab_combo_gesture::Source {
                                        device: p.record.device.clone(),
                                        dn: p.dn.clone(),
                                        hn: p.hn.clone(),
                                        gesture: event.gesture,
                                    },
                                    match kind {
                                        Kind::TabDown => crate::tab_combo_gesture::Edge::Down,
                                        Kind::TabUp => crate::tab_combo_gesture::Edge::Up,
                                        _ => crate::tab_combo_gesture::Edge::Hold,
                                    },
                                    event.elapsed,
                                );
                            }
                            continue;
                        }

                        if kind == Kind::SwitchLegacy {
                            let session = p.switch_tab_session.get_or_insert_with(|| Arc::new(()));
                            let request = SwitchTabDispatch {
                                device: p.record.device.clone(),
                                pair_id: p.record.pair_id.clone(),
                                session: Arc::downgrade(session),
                                revision,
                                os_generation,
                            };
                            let source = crate::switch_tabs_gesture::Source::Device {
                                device: p.record.device.clone(),
                                dn: p.dn.clone(),
                                hn: p.hn.clone(),
                            };
                            // Old V2 firmware sends one edge; keep its original short-press behavior.
                            request.dispatch(
                                app,
                                shared,
                                source.clone(),
                                crate::switch_tabs_gesture::Edge::Down,
                            );
                            SwitchTabDispatch {
                                device: p.record.device.clone(),
                                pair_id: p.record.pair_id.clone(),
                                session: Arc::downgrade(session),
                                revision,
                                os_generation,
                            }
                            .dispatch(
                                app,
                                shared,
                                source.clone(),
                                crate::switch_tabs_gesture::Edge::Up,
                            );
                            continue;
                        }
                        let switch_edge = match kind {
                            Kind::SwitchDown => Some(crate::switch_tabs_gesture::Edge::Down),
                            Kind::SwitchUp => Some(crate::switch_tabs_gesture::Edge::Up),
                            Kind::SwitchCancel => Some(crate::switch_tabs_gesture::Edge::Cancel),
                            _ => None,
                        };
                        if let Some(edge) = switch_edge {
                            if kind == Kind::SwitchDown {
                                p.switch_tab_session.get_or_insert_with(|| Arc::new(()));
                            }
                            if let Some(session) = p.switch_tab_session.as_ref() {
                                SwitchTabDispatch {
                                    device: p.record.device.clone(),
                                    pair_id: p.record.pair_id.clone(),
                                    session: Arc::downgrade(session),
                                    revision,
                                    os_generation,
                                }
                                .dispatch(
                                    app,
                                    shared,
                                    crate::switch_tabs_gesture::Source::Device {
                                        device: p.record.device.clone(),
                                        dn: p.dn.clone(),
                                        hn: p.hn.clone(),
                                    },
                                    edge,
                                );
                            }
                            if kind == Kind::SwitchCancel {
                                p.switch_tab_session = None;
                            }
                            continue;
                        }
                        if p.raw_capable {
                            match kind {
                                Kind::Down => {
                                    p.defer_raw_ptt(&frame, Instant::now());
                                    if let Some(ready) = p.release_raw_ptt(
                                        Instant::now(),
                                        p.submit_permission(Instant::now())
                                            && unlocked
                                            && audio_ready,
                                    ) {
                                        p.dispatch_runtime(
                                            app,
                                            shared,
                                            &ready,
                                            Kind::Down,
                                            (revision, os_generation),
                                        )?;
                                    }
                                    continue;
                                }
                                Kind::Pause | Kind::Resume => {
                                    if p.pending_ptt
                                        .is_some_and(|(press, _, _)| press == frame.press)
                                    {
                                        if let Some(ready) = p.release_raw_ptt(
                                            Instant::now(),
                                            p.submit_permission(Instant::now())
                                                && unlocked
                                                && audio_ready,
                                        ) {
                                            p.dispatch_runtime(
                                                app,
                                                shared,
                                                &ready,
                                                Kind::Down,
                                                (revision, os_generation),
                                            )?;
                                        }
                                        continue;
                                    }
                                }
                                Kind::Up | Kind::FinishNoSend | Kind::Cancel => {
                                    p.pending_ptt = None;
                                    p.raw_ptt_proof = None;
                                }
                                _ => {}
                            }
                            let owner = shared
                                .lock()
                                .map_err(|_| "host_lock")?
                                .runtime
                                .live
                                .as_ref()
                                .is_some_and(|live| {
                                    live.identity.device == p.record.device
                                        && live.identity.dn == p.dn
                                        && live.identity.hn == p.hn
                                        && (live.identity.press == frame.press
                                            || kind == Kind::Cancel)
                                });
                            if !owner {
                                continue;
                            }
                        }
                        p.dispatch_runtime(app, shared, &frame, kind, (revision, os_generation))?;
                    }
                }
                _ => {}
            }
        }
        let mut evidence = HashMap::new();
        for (id, p) in &mut peers {
            if !p.authenticated
                || p.phase.is_empty()
                || (p.record.transport == Transport::Ble && p.seq == 0)
            {
                continue;
            }
            evidence.insert(
                id.clone(),
                Evidence {
                    pair_id: p.record.pair_id.clone(),
                    dn: p.dn.clone(),
                    hn: p.hn.clone(),
                    phase: p.phase.clone(),
                    runtime_ready: p.runtime_ready,
                    ble_generation: match p.endpoint {
                        Endpoint::Ble { generation, .. } => Some(generation),
                        Endpoint::Wifi(_) => None,
                    },
                    transport: p.record.transport,
                    final_proof: p.final_proof.clone(),
                    seen: p.last_state,
                },
            );
            // BLE enrollment needs acknowledgements and state freshness only.
            // The first runtime grant follows durable desktop promotion.
            if p.record.transport == Transport::Ble
                && records
                    .get(id)
                    .is_some_and(|r| r.state != PairState::Paired)
            {
                continue;
            }
            // Only authenticated, fresh, durably paired BLE peers qualify for
            // immediate recovery. GATT subscription alone grants nothing.
            if !p.reported_online
                && p.record.transport == Transport::Ble
                && p.runtime_allowed(&records)
                && p.last_state.elapsed() < Duration::from_secs(2)
            {
                control.mark_online(&p.endpoint);
                p.reported_online = true;
            }
            if p.last_g.elapsed() >= Duration::from_millis(400) {
                p.hseq += 1;
                p.last_g = Instant::now();
                let h = shared.lock().map_err(|_| "host_lock")?;
                let paired = p.runtime_allowed(&records);
                let submit_ready = paired
                    && unlocked
                    && h.runtime.invalidate == revision
                    && h.runtime.selected.as_deref() == Some(id);
                let dictation_ready = submit_ready && audio_ready;
                let live = h.runtime.live.as_ref().filter(|l| {
                    l.identity.device == *id && l.identity.dn == p.dn && l.identity.hn == p.hn
                });
                let (press, segment) = p
                    .controls
                    .latest
                    .as_ref()
                    .map(|f| (f.press, f.segment))
                    .unwrap_or((0, 0));
                let permit = dictation_ready
                    && live.is_some_and(|l| {
                        l.held && !l.paused && l.segment == segment && l.identity.press == press
                    })
                    && h.runtime.lease.as_ref().is_some_and(|l| {
                        live.is_some_and(|s| s.identity == l.identity)
                            && l.audio_verified()
                    });
                let g = format!(
                    "X1|G|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    id,
                    p.dn,
                    p.hn,
                    p.hseq,
                    p.seq,
                    press,
                    segment,
                    u8::from(dictation_ready),
                    u8::from(submit_ready),
                    u8::from(permit)
                );
                if p.send(&control, &sign(&p.record.key, &g)) && p.raw_capable {
                    p.raw_grants
                        .retain(|(_, at, _)| at.elapsed() < crate::raw_buttons::DELIVERY);
                    p.raw_grants
                        .push_back((g[5..].into(), p.last_g, submit_ready));
                }
                if selected.as_deref() == Some(id) {
                    let token = live.map(|l| l.identity.token()).unwrap_or_default();
                    h.bridge.lock().map_err(|_| "audio_lock")?.permission(
                        &token,
                        segment,
                        permit,
                        p.last_state,
                        match &p.endpoint {
                            Endpoint::Ble { generation, .. } => Some(*generation),
                            Endpoint::Wifi(_) => None,
                        },
                    );
                }
            }
        }
        {
            let mut s = shared.lock().map_err(|_| "host_lock")?;
            s.evidence = evidence;
            s.error = None;
        }
        // Both the authenticated receive path and the playback callback check Gate.
        for _ in 0..64 {
            let (n, source) = match control.recv_audio(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    control.disable_wifi(shared, "audio_socket_failed");
                    break;
                }
            };
            if AudioFormat::from_size(n, source.transport()).is_none() {
                continue;
            }
            let Some(p) = peers
                .values_mut()
                .find(|p| p.endpoint == source && selected.as_deref() == Some(&p.record.device))
            else {
                continue;
            };
            let h = shared.lock().map_err(|_| "host_lock")?;
            if h.runtime.invalidate != revision || h.runtime.selected != selected {
                runtime::close_bridge(&h.bridge);
                continue;
            }
            if !p.authenticated
                || !p.runtime_ready
                || !matches!(p.phase.as_str(), "PAIRED" | "FINALIZED")
                || !unlocked
                || !records
                    .get(&p.record.device)
                    .is_some_and(|r| r.state == PairState::Paired)
            {
                runtime::close_bridge(&h.bridge);
                continue;
            }
            p.stats.rx[Traffic::Audio as usize] += 1;
            if p.last_state.elapsed() >= Duration::from_secs(2) {
                runtime::close_bridge(&h.bridge);
                continue;
            }
            if let Some(codec) = p.codec.as_mut() {
                h.bridge.lock().map_err(|_| "audio_lock")?.receive(
                    codec,
                    &buf[..n],
                    source.transport(),
                );
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    revoke_permissions(&control, &mut peers);
    Ok(())
}
fn revoke_permissions(socket: &Mux, peers: &mut HashMap<String, Peer>) {
    for (id, p) in peers {
        if !p.authenticated || p.hseq >= 0xffff_ffef {
            socket.close(&p.endpoint);
            continue;
        }
        p.hseq += 1;
        let (press, segment) = p
            .controls
            .latest
            .as_ref()
            .map(|f| (f.press, f.segment))
            .unwrap_or((0, 0));
        let base = format!(
            "X1|G|{id}|{}|{}|{}|{}|{press}|{segment}|0|0|0",
            p.dn, p.hn, p.hseq, p.seq
        );
        socket.retire_with_revoke(sign(&p.record.key, &base).as_bytes(), &p.endpoint);
    }
}

fn cancel(shared: &Arc<Mutex<HostState>>, app: &AppHandle, notify: bool) {
    crate::switch_tabs_gesture::cancel_device(app);
    crate::tab_combo_gesture::cancel_all(app);
    if let Ok(mut h) = shared.lock() {
        if notify {
            if let Some(live) = h.runtime.live.as_ref().filter(|l| l.held) {
                h.interruption = Some(live.identity.device.clone());
            }
        }
        runtime::close_bridge(&h.bridge);
        let identity = h
            .runtime
            .live
            .take()
            .map(|live| live.identity)
            .or_else(|| h.runtime.lease.as_ref().map(|lease| lease.identity.clone()));
        if let Some(identity) = &identity {
            h.runtime.cancelled_press = Some(identity.clone());
        }
        h.sessions.clear();
        h.evidence.clear();
        h.runtime.cancelled = true;
        drop(h);
        if let Some(identity) = identity {
            runtime::dispatch(
                app,
                Input {
                    identity,
                    seq: 0,
                    segment: 0,
                    kind: Kind::Cancel,
                    suppress: true,
                    raw_authorization: None,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_requires_committed_matching_transport_and_signed_role() {
        let now = Instant::now();
        let mut r = paired_record();
        r.transport = Transport::Ble;
        let mut p = peer(r.clone(), now);
        p.endpoint = Endpoint::Ble {
            device: r.device.clone(),
            generation: 4,
        };
        let mut records = HashMap::from([(r.device.clone(), r.clone())]);
        assert!(!p.runtime_allowed(&records));
        p.authenticated = true;
        assert!(p.runtime_allowed(&records));
        p.runtime_ready = false;
        assert!(!p.runtime_allowed(&records));
        p.runtime_ready = true;
        p.phase = "WAIT_FINAL".into();
        assert!(!p.runtime_allowed(&records));
        p.phase = "PAIRED".into();
        records.get_mut(&r.device).unwrap().state = PairState::Prepared;
        assert!(!p.runtime_allowed(&records));
        records.insert(r.device.clone(), r.clone());
        records.get_mut(&r.device).unwrap().transport = Transport::Wifi;
        assert!(!p.runtime_allowed(&records));
        records.insert(r.device.clone(), r.clone());
        records.get_mut(&r.device).unwrap().key[0] ^= 1;
        assert!(!p.runtime_allowed(&records));
        records.insert(r.device.clone(), r);
        p.endpoint = Endpoint::Wifi("127.0.0.1:3334".parse().unwrap());
        assert!(!p.runtime_allowed(&records));
    }

    fn paired_record() -> Record {
        Record {
            transport: Transport::Wifi,
            device: "AABBCCDDEEFF".into(),
            pair_id: "pair".into(),
            key: vec![42; 32],
            ssid: "test".into(),
            name: "test".into(),
            state: PairState::Paired,
        }
    }

    #[test]
    fn receive_snapshot_is_shared_and_isolated_from_transport_changes() {
        let mut host = HostState::default();
        let record = paired_record();
        let id = record.device.clone();
        host.records_mut().insert(id.clone(), record);
        let current = host.records.clone();
        assert!(Arc::ptr_eq(&current, &host.records));
        host.records_mut().get_mut(&id).unwrap().transport = Transport::Ble;
        assert_eq!(current[&id].transport, Transport::Wifi);
        assert_eq!(host.records[&id].transport, Transport::Ble);
        host.records_mut().clear();
        assert!(host.records.is_empty());
        assert_eq!(current.len(), 1);
    }

    fn peer(record: Record, now: Instant) -> Peer {
        Peer {
            record,
            endpoint: Endpoint::Wifi("127.0.0.1:3334".parse().unwrap()),
            dn: "dn".into(),
            hn: "hn".into(),
            authenticated: false,
            phase: "PAIRED".into(),
            runtime_ready: true,
            reported_online: false,
            final_proof: None,
            seq: 0,
            last_state: now,
            last_g: now,
            hseq: 0,
            began: now,
            controls: Controls::default(),
            switch_tab_session: None,
            raw_wire: RawWire {
                legacy: true,
                ..RawWire::default()
            },
            stats: ProtocolStats::new(),
            protocol_fault: None,
            raw_capable: false,
            raw_barrier: 0,
            raw_permission: None,
            raw_grants: VecDeque::new(),
            provider_gesture: None,
            provider_epoch: None,
            pending_ptt: None,
            raw_ptt_proof: None,
            raw: crate::raw_buttons::Stream::default(),
            codec: None,
            invalid_frames: 0,
            bad_tags: 0,
        }
    }

    #[test]
    fn optimized_offer_requires_ready_runtime_and_fallback_is_session_sticky() {
        let mut wire = RawWire::default();
        assert!(!wire.offer("buttonEdges2", false));
        assert!(wire.offer("buttonEdges2", true));
        assert!(wire.offer("buttonEdges1", true));
        assert!(!wire.offer("buttonEdges2", true));
        let legacy = raw_wire_frame(1, "BUTTON_STATE:0:10:0");
        assert_eq!(
            wire.delivery(&legacy, legacy.raw_event().unwrap()),
            Some(true)
        );
        let sample = raw_wire_frame(2, "BUTTON_SAMPLE:0:510:0");
        assert_eq!(wire.delivery(&sample, sample.raw_event().unwrap()), None);
    }

    fn raw_wire_frame(seq: u32, action: &str) -> Frame {
        Frame {
            seq,
            action: action.into(),
            ptt: false,
            submit: false,
            mode: "IDLE".into(),
            press: 0,
            segment: 0,
            combo: 0,
            suppress: false,
        }
    }

    #[test]
    fn baseline_loss_ack_loss_and_late_watermark_zero_snapshot() {
        let mut wire = RawWire::default();
        let mut deliver = |frame: &Frame| wire.delivery(frame, frame.raw_event().unwrap());
        let baseline = raw_wire_frame(10, "BUTTON_BASELINE:0:100:0");
        assert_eq!(deliver(&baseline), None);
        assert!(wire.offer("buttonEdges2", true));
        let edge = raw_wire_frame(11, "BUTTON_EDGE:1:120:4");
        let idle = raw_wire_frame(12, "BUTTON_SAMPLE:0:600:0");
        let mut deliver = |frame: &Frame| wire.delivery(frame, frame.raw_event().unwrap());
        assert_eq!(deliver(&edge), None);
        assert_eq!(deliver(&idle), None);
        assert_eq!(deliver(&baseline), Some(true));
        assert_eq!(deliver(&baseline), Some(true)); // original ACK was lost
        let altered = raw_wire_frame(10, "BUTTON_BASELINE:0:101:0");
        assert_eq!(deliver(&altered), None);
        assert_eq!(deliver(&idle), Some(false));
        assert_eq!(deliver(&idle), None);
        assert_eq!(deliver(&edge), Some(true)); // an optional seq cannot reject a reliable gap
        assert_eq!(deliver(&edge), Some(true));
        assert!(!wire.offer("buttonEdges1", true));
    }

    #[test]
    fn provisioning_ble_online_does_not_expire_raw_capable_peer() {
        let now = Instant::now();
        let mut record = paired_record();
        record.state = PairState::Prepared;
        let mut p = peer(record.clone(), now);
        p.authenticated = true;
        p.raw_capable = true;
        p.phase = "CANDIDATE".into();
        let mut records = HashMap::from([(record.device.clone(), record.clone())]);
        for phase in ["CANDIDATE", "PREPARED", "WAIT_FINAL", "FINALIZED"] {
            p.phase = phase.into();
            p.observe_ble_online(&records);
            assert!(!p.raw.desynchronized);
            assert!(!p.runtime_allowed(&records));
        }
        p.runtime_ready = true;
        assert!(!p.runtime_allowed(&records));
        records.get_mut(&record.device).unwrap().state = PairState::Paired;
        assert!(p.runtime_allowed(&records));
        // Even though discovery captured a Prepared record, runtime revocation
        // must still invalidate the raw stream after host commit.
        p.observe_ble_online(&records);
        assert!(p.raw.desynchronized);
        assert!(!p.runtime_allowed(&records));
    }

    fn fixture_frame(seq: u32, action: &str, state: &str) -> Frame {
        let base = format!("X1|E|device|dn|hn|{seq}|{action}|{state}");
        Frame::parse(&base.split('|').collect::<Vec<_>>()).unwrap()
    }

    fn raw_fixture(peer: &mut Peer, now: Instant, frame: &Frame) -> crate::raw_buttons::Decision {
        if !peer.controls.replay.accept(u64::from(frame.seq)) {
            return crate::raw_buttons::Decision::default();
        }
        peer.apply_raw(frame, frame.raw_event().unwrap(), now, now, true)
    }

    fn raw_peer(now: Instant) -> Peer {
        let mut peer = peer(paired_record(), now);
        peer.raw_capable = true;
        peer.controls.select_raw_buttons();
        peer.controls
            .apply(&fixture_frame(1, "STATE", "0|0|IDLE|0|0|0|0"), true, true);
        raw_fixture(
            &mut peer,
            now,
            &fixture_frame(2, "BUTTON_STATE:0:0:0", "0|0|IDLE|0|0|0|0"),
        );
        peer
    }

    #[test]
    fn raw_ptt_requires_contiguous_device_time_proof_on_either_arrival_order() {
        for proof_first in [false, true] {
            let now = Instant::now();
            let mut p = raw_peer(now);
            let down = fixture_frame(3, "DOWN", "1|0|TALK|3|3|0|0");
            let edge = fixture_frame(4, "BUTTON_EDGE:1:10:9", "1|0|TALK|3|3|0|0");
            let boundary = fixture_frame(5, "BUTTON_STATE:1:110:9", "1|0|TALK|3|3|0|0");
            let proof = fixture_frame(6, "BUTTON_STATE:1:111:9", "1|0|TALK|3|3|0|0");
            if !proof_first {
                assert_eq!(p.controls.apply(&down, true, true), vec![Kind::Down]);
                p.defer_raw_ptt(&down, now);
            }
            raw_fixture(&mut p, now + Duration::from_millis(10), &edge);
            raw_fixture(&mut p, now + Duration::from_millis(110), &boundary);
            assert!(p
                .release_raw_ptt(now + Duration::from_millis(110), true)
                .is_none());
            raw_fixture(&mut p, now + Duration::from_millis(111), &proof);
            if proof_first {
                assert_eq!(p.controls.apply(&down, true, true), vec![Kind::Down]);
                p.defer_raw_ptt(&down, now + Duration::from_millis(111));
            }
            assert_eq!(
                p.release_raw_ptt(now + Duration::from_millis(111), true)
                    .unwrap()
                    .press,
                3
            );
            assert!(p
                .release_raw_ptt(now + Duration::from_millis(112), true)
                .is_none());
            assert!(p.controls.apply(&down, true, true).is_empty());
        }
    }

    #[test]
    fn short_raw_ptt_released_before_reordered_proof_cannot_start() {
        let now = Instant::now();
        let mut p = raw_peer(now);
        let down = fixture_frame(3, "DOWN", "1|0|TALK|3|3|0|0");
        assert_eq!(p.controls.apply(&down, true, true), vec![Kind::Down]);
        p.defer_raw_ptt(&down, now);
        let up = fixture_frame(5, "UP", "0|0|IDLE|3|3|0|0");
        assert_eq!(p.controls.apply(&up, true, true), vec![Kind::Up]);
        for (seq, action, state) in [
            (6, "BUTTON_EDGE:2:80:0", "0|0|IDLE|3|3|0|0"),
            (4, "BUTTON_EDGE:1:10:9", "1|0|TALK|3|3|0|0"),
            (7, "BUTTON_STATE:2:150:0", "0|0|IDLE|3|3|0|0"),
        ] {
            let at = now + Duration::from_millis(150);
            assert!(raw_fixture(&mut p, at, &fixture_frame(seq, action, state))
                .actions
                .is_empty());
            assert!(p.release_raw_ptt(at, true).is_none());
        }
    }

    #[test]
    fn raw_combo_repairs_reordered_down_but_only_resumes_after_fresh_raw_proof() {
        let now = Instant::now();
        let mut p = raw_peer(now);
        let combo = fixture_frame(5, "COMBO_BEGIN", "1|1|COMBO|3|3|5|1");
        let resume = fixture_frame(7, "COMBO_RESUME", "1|0|TALK|3|7|5|1");
        assert_eq!(p.controls.apply(&combo, true, true), vec![Kind::Down]);
        p.defer_raw_ptt(&combo, now);
        for (seq, action, state) in [
            (4, "BUTTON_EDGE:1:10:9", "1|0|TALK|3|3|0|0"),
            (6, "BUTTON_EDGE:2:50:11", "1|1|COMBO|3|3|5|1"),
        ] {
            raw_fixture(
                &mut p,
                now + Duration::from_millis(50),
                &fixture_frame(seq, action, state),
            );
        }
        assert!(p.release_raw_ptt(now, true).is_none());
        assert!(p
            .controls
            .apply(&fixture_frame(3, "DOWN", "1|0|TALK|3|3|0|0"), true, true)
            .is_empty());
        assert_eq!(p.controls.apply(&resume, true, true), vec![Kind::Resume]);
        assert!(p.release_raw_ptt(now, true).is_none());
        raw_fixture(
            &mut p,
            now + Duration::from_millis(150),
            &fixture_frame(8, "BUTTON_EDGE:3:150:9", "1|0|TALK|3|7|5|1"),
        );
        assert!(
            p.release_raw_ptt(now + Duration::from_millis(150), true)
                .unwrap()
                .suppress
        );
    }

    #[test]
    fn triple_consumes_control_and_can_toggle_with_no_audio_permission() {
        for audio in [false, true] {
            let now = Instant::now();
            let mut p = raw_peer(now);
            let down = fixture_frame(3, "DOWN", "1|0|TALK|3|3|0|0");
            if p.controls.apply(&down, audio, true).contains(&Kind::Down) {
                p.defer_raw_ptt(&down, now);
            }
            for (seq, action, state) in [
                (4, "BUTTON_EDGE:1:10:9", "1|0|TALK|3|3|0|0"),
                (6, "BUTTON_EDGE:2:109:15", "1|1|COMBO|3|3|5|1"),
            ] {
                assert!(raw_fixture(
                    &mut p,
                    now + Duration::from_millis(109),
                    &fixture_frame(seq, action, state)
                )
                .actions
                .is_empty());
            }
            p.controls.apply(
                &fixture_frame(5, "COMBO_BEGIN", "1|1|COMBO|3|3|5|1"),
                audio,
                true,
            );
            assert!(p.pending_ptt.is_none());
            p.controls.apply(
                &fixture_frame(7, "COMBO_RESUME", "1|0|TALK|3|7|5|1"),
                audio,
                true,
            );
            let held = fixture_frame(8, "BUTTON_EDGE:3:490:13", "1|0|TALK|3|7|5|1");
            assert!(raw_fixture(&mut p, now + Duration::from_millis(490), &held)
                .actions
                .is_empty());
            assert!(p
                .release_raw_ptt(now + Duration::from_millis(490), audio)
                .is_none());
            let end = fixture_frame(10, "BUTTON_EDGE:4:520:0", "0|0|FINISH_NO_SEND|3|7|5|1");
            let at = now + Duration::from_millis(520);
            assert_eq!(
                raw_fixture(&mut p, at, &end).actions[0].0,
                crate::raw_buttons::Action::ToggleProvider
            );
            assert!(raw_fixture(&mut p, at, &end).actions.is_empty());
        }
    }

    #[test]
    fn receiver_requires_authorized_peer_for_switch_edges_without_audio() {
        let record = paired_record();
        let device = record.device.clone();
        let mut records = HashMap::from([(device.clone(), record.clone())]);
        let now = Instant::now();
        let mut peer = peer(record, now);
        let state = Frame::parse(&[
            "X1", "E", &device, "dn", "hn", "1", "STATE", "0", "0", "IDLE", "0", "0", "0", "0",
        ])
        .unwrap();
        peer.controls.apply(&state, false, false);
        let mut down = Frame {
            seq: 1,
            action: "SWITCH_DOWN".into(),
            ..state
        };
        let mut apply = |peer: &mut Peer, records: &HashMap<String, Record>, unlocked, selected| {
            down.seq += 1;
            peer.apply_controls(
                &down,
                peer.runtime_allowed(records),
                unlocked,
                selected,
                false,
            )
        };
        assert!(apply(&mut peer, &records, true, Some(&device)).is_empty());
        peer.authenticated = true;
        peer.runtime_ready = false;
        assert!(apply(&mut peer, &records, true, Some(&device)).is_empty());
        peer.runtime_ready = true;
        peer.phase.clear();
        assert!(apply(&mut peer, &records, true, Some(&device)).is_empty());
        peer.phase = "PAIRED".into();
        records.get_mut(&device).unwrap().state = PairState::Prepared;
        assert!(apply(&mut peer, &records, true, Some(&device)).is_empty());
        records.get_mut(&device).unwrap().state = PairState::Paired;
        assert!(apply(&mut peer, &records, true, Some("other")).is_empty());
        assert!(apply(&mut peer, &records, false, Some(&device)).is_empty());
        assert_eq!(
            apply(&mut peer, &records, true, Some(&device)),
            vec![Kind::SwitchDown]
        );
        let release = Frame {
            seq: down.seq + 1,
            action: "SWITCH_UP".into(),
            ..down
        };
        assert_eq!(
            peer.apply_controls(&release, true, true, Some(&device), false),
            vec![Kind::SwitchUp]
        );
        let mut timed = Frame {
            seq: release.seq + 1,
            action: format!("TAB_DOWN:{}:0", release.seq + 1),
            submit: true,
            ..release.clone()
        };
        assert!(peer
            .apply_controls(&timed, true, false, Some(&device), false)
            .is_empty());
        timed.seq += 1;
        timed.action = format!("TAB_DOWN:{}:0", timed.seq);
        assert!(peer
            .apply_controls(&timed, true, true, Some("other"), false)
            .is_empty());
        timed.seq += 1;
        timed.action = format!("TAB_DOWN:{}:0", timed.seq);
        assert_eq!(
            peer.apply_controls(&timed, true, true, Some(&device), false),
            vec![Kind::TabDown]
        );
        let hold = Frame {
            seq: timed.seq + 1,
            action: format!("TAB_HOLD:{}:400", timed.seq),
            ..timed
        };
        assert_eq!(
            peer.apply_controls(&hold, true, false, Some(&device), false),
            vec![Kind::TabCancel]
        );
        assert!(peer
            .controls
            .latest
            .as_ref()
            .is_some_and(|s| s.action == "STATE"));
        peer.raw_capable = true;
        for action in ["SUBMIT", "SWITCH_DOWN", "SWITCH_TAB", "TAB_DOWN:50:0"] {
            let legacy = Frame {
                seq: 50,
                action: action.into(),
                submit: action == "SUBMIT" || action.starts_with("TAB_"),
                ..release.clone()
            };
            assert!(peer
                .apply_controls(&legacy, true, true, Some(&device), true)
                .is_empty());
        }
        assert_eq!(peer.controls.latest.unwrap().action, "STATE");
    }
    #[test]
    fn queued_switch_event_rechecks_authorization_without_touching_bridge() {
        let record = paired_record();
        let device = record.device.clone();
        let session = Arc::new(());
        let request = SwitchTabDispatch {
            device: device.clone(),
            pair_id: record.pair_id.clone(),
            session: Arc::downgrade(&session),
            revision: 0,
            os_generation: 3,
        };
        let mut host = HostState {
            ready: true,
            ..HostState::default()
        };
        host.records_mut().insert(device.clone(), record);
        assert!(!request.allowed(&host, true, 3));
        host.runtime.selected = Some(device.clone());
        let bridge = Arc::clone(&host.bridge);
        bridge.lock().unwrap().gate = true;
        assert!(request.allowed(&host, true, 3));
        assert!(bridge.lock().unwrap().gate);
        assert!(!request.allowed(&host, false, 3));
        assert!(!request.allowed(&host, true, 4));
        host.runtime.invalidate += 1;
        assert!(!request.allowed(&host, true, 3));
        host.runtime.invalidate -= 1;
        host.records_mut().get_mut(&device).unwrap().state = PairState::Quarantined;
        assert!(!request.allowed(&host, true, 3));
        host.records_mut().get_mut(&device).unwrap().state = PairState::Paired;
        drop(session);
        assert!(!request.allowed(&host, true, 3));
        assert!(bridge.lock().unwrap().gate);
        assert!(host.runtime.live.is_none());
    }
}
