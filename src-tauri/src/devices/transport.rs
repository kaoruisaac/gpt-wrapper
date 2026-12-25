//! Native transports terminate at this boundary; the Host state machine is shared.
mod discovery;
pub(super) fn timing_enabled() -> bool {
    discovery::timing()
}
use super::{
    audio::AudioFormat,
    ble,
    ble_frame::{self, Decoder},
    host::HostState,
    store::{Record, Transport},
    wire::*,
};
use discovery::{Attempt, Schedule, Window};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum Endpoint {
    Wifi(SocketAddr),
    Ble { device: String, generation: u64 },
}
impl Endpoint {
    pub fn transport(&self) -> Transport {
        match self {
            Self::Wifi(_) => Transport::Wifi,
            Self::Ble { .. } => Transport::Ble,
        }
    }
}
pub fn ble_key(r: &Record) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(&r.key).expect("HMAC key");
    mac.update(format!("GPTW-BLE-runtime-v1|{}|{}", r.device, r.pair_id).as_bytes());
    mac.finalize().into_bytes().to_vec()
}
fn seal(r: &Record, p: &[u8]) -> Option<Vec<u8>> {
    Some(
        sign(
            &zeroize::Zeroizing::new(ble_key(r)),
            &format!("BT1|runtime|{}|{}", r.pair_id, std::str::from_utf8(p).ok()?),
        )
        .into_bytes(),
    )
}
fn open(r: &Record, p: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(p).ok()?;
    verified_bounded(&zeroize::Zeroizing::new(ble_key(r)), text, 768)?;
    let prefix = format!("BT1|runtime|{}|", r.pair_id);
    Some(
        text.strip_prefix(&prefix)?
            .rsplit_once('|')?
            .0
            .as_bytes()
            .to_vec(),
    )
}
pub(super) const BLE_PAIRING_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RuntimeStep {
    AwaitingScan,
    Scanning,
    Advertisement,
    Connecting,
    DeviceOpen,
    Service,
    Characteristics,
    ControlSubscribed,
    AudioSubscribed,
    SessionActive,
    ControlFrame,
    Authenticated,
    Version,
    FinalProof,
    IdleState,
}

pub(super) struct RuntimePairing {
    pub device: String,
    pub began: Instant,
    pub deadline: Instant,
    pub generation: u64,
    pub link_alive: Option<Arc<AtomicBool>>,
    pub attempts: u32,
    pub reached: RuntimeStep,
    pub last_error: Option<String>,
    pub terminal_error: Option<&'static str>,
    previous: Option<(u64, RuntimeStep)>,
    history: VecDeque<String>,
}

impl RuntimePairing {
    pub fn new(device: String) -> Self {
        let began = Instant::now();
        Self {
            device,
            began,
            deadline: began + BLE_PAIRING_WINDOW,
            generation: 0,
            link_alive: None,
            attempts: 0,
            reached: RuntimeStep::AwaitingScan,
            last_error: None,
            terminal_error: None,
            previous: None,
            history: VecDeque::new(),
        }
    }

    pub fn active_generation(&self, generation: Option<u64>) -> bool {
        generation == Some(self.generation)
            && self
                .link_alive
                .as_ref()
                .is_some_and(|alive| alive.load(Ordering::SeqCst))
    }

    pub fn report(&mut self, step: RuntimeStep) {
        if self.previous == Some((self.generation, step)) {
            return;
        }
        self.previous = Some((self.generation, step));
        self.reached = self.reached.max(step);
        self.log(format!("step={step:?}"));
    }

    pub fn error(&mut self, reason: &str) {
        if self.last_error.as_deref() != Some(reason) {
            self.log(format!("error={reason}"));
        }
        self.last_error = Some(reason.into());
    }

    fn log(&mut self, event: String) {
        let entry = format!(
            "{event} generation={} attempt={} elapsed_ms={}",
            self.generation,
            self.attempts,
            self.began.elapsed().as_millis()
        );
        if self.history.len() >= 24 {
            self.history.pop_front();
        }
        eprintln!("[esp32-pairing] ble_runtime {entry}");
        self.history.push_back(entry);
    }

    pub fn history(&self) -> String {
        self.history.iter().cloned().collect::<Vec<_>>().join(" / ")
    }

    #[cfg(target_os = "macos")]
    pub fn fail_authentication(&mut self) {
        const REASON: &str = "ble_runtime_authentication_failed";
        self.terminal_error = Some(REASON);
        if let Some(alive) = &self.link_alive {
            alive.store(false, Ordering::SeqCst);
        }
        self.error(REASON);
    }

    pub fn timeout(&self, proof: bool, fresh: bool) -> &'static str {
        if self.reached < RuntimeStep::Advertisement {
            "ble_runtime_discovery_timeout"
        } else if self.reached < RuntimeStep::SessionActive {
            "ble_runtime_gatt_failed"
        } else if self.reached < RuntimeStep::Version {
            "ble_runtime_auth_timeout"
        } else if !proof {
            "ble_runtime_final_proof_timeout"
        } else if !fresh {
            "ble_runtime_idle_state_timeout"
        } else {
            "ble_runtime_completion_timeout"
        }
    }
}

pub(super) fn runtime_step(shared: &Mutex<HostState>, endpoint: &Endpoint, step: RuntimeStep) {
    if let Endpoint::Ble { device, generation } = endpoint {
        if let Ok(mut h) = shared.lock() {
            if let Some(p) = h
                .ble_pairing
                .as_mut()
                .filter(|p| p.device == *device && p.generation == *generation)
            {
                p.report(step);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Traffic {
    Reliable,
    Deadline,
    Snapshot,
    Audio,
}

impl Traffic {
    pub(super) fn of(packet: &[u8]) -> Self {
        let mut fields = packet.split(|&byte| byte == b'|');
        if fields.next() != Some(b"X1") {
            return Self::Reliable;
        }
        match fields.next() {
            Some(b"A" | b"G" | b"K") => Self::Deadline,
            Some(b"E") => match fields.nth(4) {
                Some(b"STATE" | b"RESET" | b"UP" | b"COMBO_END") => Self::Deadline,
                Some(action) if action.starts_with(b"BUTTON_SAMPLE:") => Self::Snapshot,
                _ => Self::Reliable,
            },
            _ => Self::Reliable,
        }
    }
}

const QUEUE_AGE: Duration = Duration::from_millis(400);
const FRAGMENT_AGE: Duration = Duration::from_millis(200);
struct OutboundPacket {
    bytes: Vec<u8>,
    at: Instant,
    traffic: Traffic,
    terminal: bool,
}

struct OutboundQueue {
    required: VecDeque<OutboundPacket>,
    urgent: VecDeque<OutboundPacket>,
    urgent_run: u8,
    high: usize,
    oldest: Duration,
}

impl Default for OutboundQueue {
    fn default() -> Self {
        Self {
            required: VecDeque::new(),
            urgent: VecDeque::new(),
            urgent_run: 0,
            high: 0,
            oldest: Duration::ZERO,
        }
    }
}

impl OutboundQueue {
    fn push(&mut self, p: &[u8], at: Instant, capacity: usize) -> Result<(), &'static str> {
        let traffic = Traffic::of(p);
        let lane = if traffic == Traffic::Deadline {
            &mut self.urgent
        } else {
            &mut self.required
        };
        if lane.iter().any(|queued| queued.bytes == p) {
            return Ok(());
        }
        if lane.len() == capacity {
            return Err("ble_control_tx_overflow");
        }
        lane.push_back(OutboundPacket {
            bytes: p.into(),
            at,
            traffic,
            terminal: false,
        });
        self.high = self.high.max(self.required.len() + self.urgent.len());
        Ok(())
    }

    fn retire(&mut self, packet: &[u8], now: Instant) {
        self.required.clear();
        self.urgent.clear();
        self.urgent.push_front(OutboundPacket {
            bytes: packet.into(),
            at: now,
            traffic: Traffic::Deadline,
            terminal: true,
        });
    }

    fn pop(&mut self, now: Instant) -> Result<Option<OutboundPacket>, &'static str> {
        if [&self.required, &self.urgent].into_iter().any(|lane| {
            lane.front()
                .is_some_and(|p| now.saturating_duration_since(p.at) >= QUEUE_AGE)
        }) {
            return Err("ble_control_queue_deadline");
        }
        let next = if !self.urgent.is_empty() && (self.required.is_empty() || self.urgent_run < 3) {
            self.urgent_run = self.urgent_run.saturating_add(1);
            self.urgent.pop_front()
        } else {
            self.urgent_run = 0;
            self.required.pop_front()
        };
        if let Some(p) = &next {
            self.oldest = self.oldest.max(now.saturating_duration_since(p.at));
        }
        Ok(next)
    }
}

type Outbound = Arc<(Mutex<OutboundQueue>, Condvar)>;
type GrantSends = Arc<Mutex<VecDeque<(u32, Instant)>>>;

fn grant_sequence(packet: &[u8]) -> Option<u32> {
    if !packet.starts_with(b"X1|G|") {
        return None;
    }
    std::str::from_utf8(packet.split(|&b| b == b'|').nth(5)?)
        .ok()?
        .parse()
        .ok()
}

struct Route {
    generation: u64,
    attempt: Arc<Attempt>,
    send: Outbound,
    failure: Arc<Mutex<Option<String>>>,
    grants: GrantSends,
    alive: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
}
type Routes = Arc<Mutex<HashMap<String, Route>>>;
struct Packet {
    endpoint: Endpoint,
    bytes: Vec<u8>,
    at: Instant,
}
#[derive(Clone, Default)]
struct SnapshotInbox(Arc<Mutex<HashMap<Endpoint, Packet>>>);

impl SnapshotInbox {
    fn push(&self, packet: Packet) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut q| q.insert(packet.endpoint.clone(), packet).is_some())
    }

    fn pop(&self) -> Option<Packet> {
        let mut q = self.0.lock().ok()?;
        let first = q.values().min_by_key(|p| p.at)?.endpoint.clone();
        q.remove(&first)
    }

    fn clear(&self, endpoint: &Endpoint) {
        if let Ok(mut q) = self.0.lock() {
            q.remove(endpoint);
        }
    }
}

#[derive(Clone, Default)]
struct AudioInbox {
    queue: Arc<Mutex<VecDeque<Packet>>>,
    // Shared across BLE routes, matching the existing single mux inbox.
    evictions: Arc<AtomicU64>,
    age_drops: Arc<AtomicU64>,
}
impl AudioInbox {
    fn push(&self, p: Packet) {
        if let Ok(mut q) = self.queue.lock() {
            if q.len() >= 4 {
                q.pop_front();
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
            q.push_back(p);
        }
    }
    fn pop(&self) -> Option<Packet> {
        self.queue.lock().ok()?.pop_front()
    }
}
pub struct Mux {
    control: Option<UdpSocket>,
    audio: Option<UdpSocket>,
    incoming: Receiver<Packet>,
    incoming_snapshots: SnapshotInbox,
    incoming_audio: AudioInbox,
    routes: Routes,
    wake: Arc<AtomicBool>,
    lifetime: Arc<AtomicBool>,
}
impl Mux {
    pub fn new(shared: Arc<Mutex<HostState>>, stop: Arc<AtomicBool>) -> Self {
        let control = bind(3335);
        let audio = bind(3333);
        if let Ok(mut h) = shared.lock() {
            h.wifi_ready = control.is_ok() && audio.is_ok();
            h.wifi_error = control
                .as_ref()
                .err()
                .or(audio.as_ref().err())
                .map(ToString::to_string);
        }
        let (tx, incoming) = mpsc::sync_channel(128);
        let incoming_snapshots = SnapshotInbox::default();
        let snapshots = incoming_snapshots.clone();
        let incoming_audio = AudioInbox::default();
        let atx = incoming_audio.clone();
        let routes = Arc::new(Mutex::new(HashMap::<String, Route>::new()));
        let all_routes = routes.clone();
        let lifetime = Arc::new(AtomicBool::new(true));
        let manager_lifetime = lifetime.clone();
        let wake = Arc::new(AtomicBool::new(false));
        let manager_wake = wake.clone();
        thread::spawn(move || {
            let _apartment = match ble::Apartment::enter() {
                Ok(apartment) => apartment,
                Err(error) => {
                    if let Ok(mut h) = shared.lock() {
                        h.ble_error = Some(error);
                    }
                    return;
                }
            };
            if let Ok(mut h) = shared.lock() {
                h.ble_discovery_worker = Some(thread::current());
            }
            let mut windows = HashMap::<String, Window>::new();
            // At most one loss per live route before this manager scans again.
            let (lost_tx, losses) = mpsc::channel::<(String, Instant)>();
            let mut priority = None;
            let mut retry_candidate_at = Instant::now();
            let mut schedule = Schedule::immediate(Instant::now());
            while !stop.load(Ordering::SeqCst) && manager_lifetime.load(Ordering::SeqCst) {
                let mut recover = false;
                for (device, detected) in losses.try_iter() {
                    windows.insert(device, Window::new(detected, "reconnect"));
                    recover = true;
                }
                if manager_wake.swap(false, Ordering::SeqCst) || recover {
                    schedule = Schedule::immediate(Instant::now());
                }
                let focus = || {
                    shared.lock().ok().and_then(|h| {
                        h.ble_pairing
                            .as_ref()
                            .filter(|p| {
                                p.deadline > Instant::now()
                                    && h.records.contains_key(&p.device)
                                    && p.terminal_error.is_none()
                            })
                            .map(|p| (p.device.clone(), p.deadline))
                    })
                };
                let pairing = focus();
                if pairing != priority {
                    if let Some((id, deadline)) = &pairing {
                        windows.insert(
                            id.clone(),
                            Window::new(*deadline - BLE_PAIRING_WINDOW, "pairing"),
                        );
                    }
                    priority = pairing.clone();
                    retry_candidate_at = Instant::now();
                    schedule = Schedule::immediate(retry_candidate_at);
                }
                let candidate_missing = pairing
                    .as_ref()
                    .is_some_and(|(id, _)| !all_routes.lock().is_ok_and(|m| m.contains_key(id)));
                if let Some(wait) = schedule.wait(
                    candidate_missing.then_some(retry_candidate_at),
                    ble::ENROLLING.load(Ordering::SeqCst),
                    Instant::now(),
                ) {
                    thread::park_timeout(wait);
                    continue;
                }
                let records = shared
                    .lock()
                    .map(|h| {
                        h.records
                            .values()
                            .filter(|r| {
                                r.transport == Transport::Ble
                                    && (r.state == super::store::PairState::Paired
                                        || pairing.as_ref().is_some_and(|(id, _)| id == &r.device))
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                windows.retain(|id, _| records.iter().any(|r| &r.device == id));
                if let Ok(mut routes) = all_routes.lock() {
                    for (id, route) in routes.iter_mut() {
                        if !records.iter().any(|record| &record.device == id) {
                            route.alive.store(false, Ordering::SeqCst);
                        }
                    }
                }
                if records.is_empty() {
                    thread::park_timeout(Duration::from_millis(100));
                    schedule.next = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                if records
                    .iter()
                    .all(|r| all_routes.lock().is_ok_and(|m| m.contains_key(&r.device)))
                {
                    schedule.next = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                let Ok(_scan) = ble::DISCOVERY.try_lock() else {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let candidate = pairing.as_ref().filter(|_| candidate_missing);
                if candidate.is_some() {
                    if let Ok(mut h) = shared.lock() {
                        if let Some(p) = h.ble_pairing.as_mut() {
                            p.report(RuntimeStep::Scanning);
                        }
                    }
                }
                // Take one snapshot so a route lost during scanning cannot be
                // reopened from an unrelated scan before its loss is consumed.
                let missing: Vec<_> = {
                    let Ok(routes) = all_routes.lock() else { break };
                    // A retirement may race the wake check above. Losses are
                    // published before removal while holding this same lock.
                    if let Ok((id, detected)) = losses.try_recv() {
                        windows.insert(id, Window::new(detected, "reconnect"));
                        schedule = Schedule::immediate(Instant::now());
                        continue;
                    }
                    records
                        .into_iter()
                        .filter(|r| candidate.is_none_or(|(id, _)| *id == r.device))
                        .filter(|r| !routes.contains_key(&r.device))
                        .collect()
                };
                if missing.is_empty() {
                    continue;
                }
                let scan = Instant::now();
                for r in &missing {
                    windows
                        .entry(r.device.clone())
                        .or_insert_with(|| Window::new(scan, "initial"));
                }
                let expected = Window::target(
                    missing
                        .iter()
                        .map(|r| (r.device.as_str(), &windows[&r.device])),
                );
                let targets = ble::runtime_scan(
                    expected.as_deref(),
                    Duration::from_secs(if candidate.is_some() { 2 } else { 5 }),
                    &|| {
                        manager_lifetime.load(Ordering::SeqCst)
                            && !stop.load(Ordering::SeqCst)
                            && !ble::ENROLLING.load(Ordering::SeqCst)
                            && focus() == pairing
                            && (candidate_missing
                                || pairing.as_ref().is_none_or(|(id, _)| {
                                    all_routes.lock().is_ok_and(|m| m.contains_key(id))
                                }))
                    },
                );
                drop(_scan);
                if discovery::timing() {
                    let outcome = match &targets {
                        Err(_) => "error",
                        Ok(list)
                            if missing.iter().any(|r| {
                                list.iter()
                                    .any(|t| t.name == format!("GPTW_BLE_{}", &r.device[6..]))
                            }) =>
                        {
                            "match"
                        }
                        Ok(_) => "miss",
                    };
                    eprintln!(
                        "[ble-scan] outcome={outcome} elapsed_ms={} targeted={}",
                        scan.elapsed().as_millis(),
                        expected.is_some()
                    );
                }
                if candidate.is_some() {
                    let retry_ms = if cfg!(target_os = "macos") {
                        shared
                            .lock()
                            .ok()
                            .and_then(|h| {
                                h.ble_pairing
                                    .as_ref()
                                    .filter(|p| p.terminal_error.is_none())
                                    .map(|p| 300 * (1 + u64::from(p.attempts.min(2))))
                            })
                            .unwrap_or(300)
                    } else {
                        300
                    };
                    retry_candidate_at = Instant::now() + Duration::from_millis(retry_ms);
                }
                if focus() != pairing {
                    continue;
                }
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match targets {
                    Err(e) => {
                        if let Ok(mut h) = shared.lock() {
                            if candidate.is_some() {
                                if let Some(p) = h.ble_pairing.as_mut() {
                                    p.error(&e);
                                }
                            } else {
                                h.ble_error = Some(e);
                            }
                        }
                    }
                    Ok(targets) => {
                        for r in missing {
                            if stop.load(Ordering::SeqCst) || ble::ENROLLING.load(Ordering::SeqCst)
                            {
                                break;
                            }
                            // Name is only a bounded candidate filter; signed pair-key proof authenticates it.
                            let name = format!("GPTW_BLE_{}", &r.device[6..]);
                            let matching: Vec<_> =
                                targets.iter().filter(|t| t.name == name).collect();
                            if matching.is_empty() {
                                if candidate.is_some() {
                                    if let Ok(mut h) = shared.lock() {
                                        if let Some(p) = h.ble_pairing.as_mut() {
                                            p.error("ble_runtime_scan_no_match");
                                        }
                                    }
                                }
                                continue;
                            }
                            static GENERATION: AtomicU64 = AtomicU64::new(1);
                            let generation = GENERATION.fetch_add(1, Ordering::SeqCst);
                            let clock = Arc::new(
                                windows
                                    .get_mut(&r.device)
                                    .expect("missing device window")
                                    .start(scan, generation),
                            );
                            clock.step(RuntimeStep::Advertisement);
                            let lost_tx = lost_tx.clone();
                            let alive = Arc::new(AtomicBool::new(true));
                            let mut target = matching[0].clone();
                            let mut attempt = 0;
                            if candidate.is_some() {
                                if let Ok(mut h) = shared.lock() {
                                    if let Some(p) =
                                        h.ble_pairing.as_mut().filter(|p| p.device == r.device)
                                    {
                                        target =
                                            matching[p.attempts as usize % matching.len()].clone();
                                        p.generation = generation;
                                        p.link_alive = Some(alive.clone());
                                        p.attempts += 1;
                                        attempt = p.attempts;
                                        p.report(RuntimeStep::Advertisement);
                                    }
                                }
                            }
                            let pairing_deadline = candidate.map(|(_, deadline)| *deadline);
                            let receive = Outbound::default();
                            let grants = GrantSends::default();
                            let writer_failure = Arc::new(Mutex::new(None::<String>));
                            let snapshots = snapshots.clone();
                            let ready = Arc::new(AtomicBool::new(false));
                            if let Ok(mut m) = all_routes.lock() {
                                m.insert(
                                    r.device.clone(),
                                    Route {
                                        generation,
                                        attempt: clock.clone(),
                                        send: receive.clone(),
                                        failure: writer_failure.clone(),
                                        grants: grants.clone(),
                                        alive: alive.clone(),
                                        ready: ready.clone(),
                                    },
                                );
                            }
                            let routes = all_routes.clone();
                            let lifetime = manager_lifetime.clone();
                            let shared = shared.clone();
                            let stop = stop.clone();
                            let tx = tx.clone();
                            let atx = atx.clone();
                            thread::spawn(move || {
                                let mut detected = None;
                                let result = (|| -> Result<(), String> {
                                    let _apartment = ble::Apartment::enter()?;
                                    let endpoint = Endpoint::Ble {
                                        device: r.device.clone(),
                                        generation,
                                    };
                                    let now = Instant::now();
                                    let connect_deadline = pairing_deadline
                                        .map_or(now + Duration::from_secs(20), |deadline| {
                                            deadline.min(now + Duration::from_secs(8))
                                        });
                                    let active = || {
                                        !stop.load(Ordering::SeqCst)
                                            && lifetime.load(Ordering::SeqCst)
                                            && alive.load(Ordering::SeqCst)
                                            && !ble::ENROLLING.load(Ordering::SeqCst)
                                            && Instant::now() < connect_deadline
                                            && shared.lock().is_ok_and(|h| {
                                                h.records.get(&r.device).is_some_and(|n| {
                                                    n.pair_id == r.pair_id
                                                        && n.transport == r.transport
                                                        && n.key == r.key
                                                }) && h.ble_pairing.as_ref().is_none_or(|p| {
                                                    p.device == r.device
                                                        || p.deadline <= Instant::now()
                                                        || routes.lock().is_ok_and(|m| {
                                                            m.get(&p.device).is_some_and(|route| {
                                                                route.ready.load(Ordering::SeqCst)
                                                            })
                                                        })
                                                })
                                            })
                                    };
                                    let link = {
                                        let guard = loop {
                                            if !active() {
                                                return Err(
                                                    "ble_runtime_connect_cancelled_or_deadline"
                                                        .into(),
                                                );
                                            }
                                            if let Ok(guard) = ble::DISCOVERY.try_lock() {
                                                break guard;
                                            }
                                            thread::sleep(Duration::from_millis(20));
                                        };
                                        let step = |step| {
                                            clock.step(step);
                                            if step != RuntimeStep::DeviceOpen {
                                                runtime_step(&shared, &endpoint, step);
                                            }
                                        };
                                        step(RuntimeStep::Connecting);
                                        let result = ble::RuntimeLink::connect(
                                            &target, &active, &step, generation, attempt,
                                        );
                                        drop(guard);
                                        result?
                                    };
                                    let payload = link.payload()?.min(512);
                                    if payload < 20 {
                                        return Err(format!(
                                            "ble_att_payload_bounds size={payload}"
                                        ));
                                    }
                                    let writer = link.writer()?;
                                    if discovery::timing() {
                                        eprintln!("[ble-payload] generation={generation} att_payload={payload}");
                                    }
                                    ready.store(true, Ordering::SeqCst);
                                    if let Ok(mut h) = shared.lock() {
                                        h.ble_error = None;
                                        h.ble_status.insert(
                                            r.device.clone(),
                                            format!("GATT subscribed; ATT payload {payload}"),
                                        );
                                    }
                                    let writer_alive = alive.clone();
                                    let writer_stop = stop.clone();
                                    let writer_lifetime = lifetime.clone();
                                    let writer_record = r.clone();
                                    let failure = writer_failure.clone();
                                    let shutdown_queue = receive.clone();
                                    let writer_thread = thread::spawn(move || {
                                        let result = (|| -> Result<(), String> {
                                            let _apartment = ble::Apartment::enter()?;
                                            let mut id = 0u32;
                                            let mut stats_at = Instant::now();
                                            let mut sent = [0u32; 4];
                                            let mut fragments = 0u32;
                                            let mut send_max = Duration::ZERO;
                                            while !writer_stop.load(Ordering::SeqCst)
                                                && writer_lifetime.load(Ordering::SeqCst)
                                                && writer_alive.load(Ordering::SeqCst)
                                            {
                                                let p = {
                                                    let q = receive
                                                        .0
                                                        .lock()
                                                        .map_err(|_| "ble_queue_lock")?;
                                                    let (mut q, _) = receive
                                                        .1
                                                        .wait_timeout_while(
                                                            q,
                                                            Duration::from_millis(100),
                                                            |q| {
                                                                writer_alive.load(Ordering::SeqCst)
                                                                    && q.required.is_empty()
                                                                    && q.urgent.is_empty()
                                                            },
                                                        )
                                                        .map_err(|_| "ble_queue_lock")?;
                                                    if !writer_alive.load(Ordering::SeqCst) {
                                                        break;
                                                    }
                                                    if stats_at.elapsed() >= Duration::from_secs(10)
                                                    {
                                                        eprintln!("[esp32-ble] tx_stats generation={generation} elapsed_ms={} tx={sent:?} fragments={fragments} depth={} high={} oldest_ms={} send_max_ms={} att_payload={}",
                                                            stats_at.elapsed().as_millis(), q.required.len() + q.urgent.len(),
                                                            q.high, q.oldest.as_millis(), send_max.as_millis(), writer.payload()?);
                                                        stats_at = Instant::now();
                                                        sent = [0; 4];
                                                        fragments = 0;
                                                        q.high = q.required.len() + q.urgent.len();
                                                        q.oldest = Duration::ZERO;
                                                        send_max = Duration::ZERO;
                                                    }
                                                    q.pop(Instant::now())?
                                                };
                                                let Some(p) = p else { continue };
                                                id = id
                                                    .checked_add(1)
                                                    .ok_or("ble_frame_id_exhausted")?;
                                                let sealed = seal(&writer_record, &p.bytes)
                                                    .ok_or("ble_control_encode")?;
                                                let payload = writer.payload()?.min(512);
                                                if payload < 20 {
                                                    return Err(format!(
                                                        "ble_att_payload_bounds size={payload}"
                                                    ));
                                                }
                                                let deadline = Instant::now() + FRAGMENT_AGE;
                                                for fragment in
                                                    ble_frame::encode(1, id, &sealed, payload)
                                                        .ok_or("ble_fragment_bounds")?
                                                {
                                                    if writer_stop.load(Ordering::SeqCst)
                                                        || !writer_lifetime.load(Ordering::SeqCst)
                                                        || !writer_alive.load(Ordering::SeqCst)
                                                    {
                                                        return Ok(());
                                                    }
                                                    let remaining = deadline
                                                        .saturating_duration_since(Instant::now());
                                                    if remaining.is_zero() {
                                                        return Err("ble_fragment_deadline".into());
                                                    }
                                                    writer.write(&fragment, remaining)?;
                                                    fragments += 1;
                                                }
                                                sent[p.traffic as usize] += 1;
                                                let completed = Instant::now();
                                                send_max = send_max
                                                    .max(completed.saturating_duration_since(p.at));
                                                if let Some(sequence) = grant_sequence(&p.bytes) {
                                                    if let Ok(mut recent) = grants.lock() {
                                                        if recent.len() == 8 {
                                                            recent.pop_front();
                                                        }
                                                        recent.push_back((sequence, completed));
                                                    }
                                                }
                                                if p.terminal {
                                                    return Err("host_permission_revoked".into());
                                                }
                                            }
                                            Ok(())
                                        })();
                                        if let Err(e) = result {
                                            if let Ok(mut f) = failure.lock() {
                                                f.get_or_insert(e);
                                            }
                                        }
                                        writer_alive.store(false, Ordering::SeqCst);
                                    });
                                    let mut decoder = Decoder::default();
                                    let mut first_control = false;
                                    let mut rx_at = Instant::now();
                                    let mut rx = [0u32; 4];
                                    let mut rx_fragments = 0u32;
                                    let mut replacements = 0u32;
                                    let mut decode_drops = 0u64;
                                    let mut audio_frames = [0u64; 2];
                                    let mut audio_bytes = [0u64; 2];
                                    let mut evictions = atx.evictions.load(Ordering::Relaxed);
                                    let mut age_drops = atx.age_drops.load(Ordering::Relaxed);
                                    let ready_at = Instant::now();
                                    let receive_result = (|| -> Result<(), String> {
                                        while !stop.load(Ordering::SeqCst)
                                            && lifetime.load(Ordering::SeqCst)
                                            && alive.load(Ordering::SeqCst)
                                        {
                                            let valid_record = shared.lock().is_ok_and(|h| {
                                                h.records.get(&r.device).is_some_and(|n| {
                                                    n.transport == r.transport
                                                        && n.pair_id == r.pair_id
                                                        && n.key == r.key
                                                })
                                            });
                                            if !valid_record {
                                                break;
                                            }
                                            if let Some(deadline) = pairing_deadline {
                                                let awaiting = shared.lock().is_ok_and(|h| {
                                                    h.ble_pairing.as_ref().is_some_and(|p| {
                                                        p.device == r.device
                                                            && p.generation == generation
                                                    })
                                                });
                                                if awaiting
                                                    && (Instant::now() >= deadline
                                                        || ready_at.elapsed()
                                                            >= Duration::from_secs(8))
                                                {
                                                    return Err(if first_control {
                                                        "ble_runtime_attempt_expired"
                                                    } else {
                                                        "ble_runtime_control_timeout"
                                                    }
                                                    .into());
                                                }
                                            }
                                            if rx_at.elapsed() >= Duration::from_secs(10) {
                                                let total_evictions =
                                                    atx.evictions.load(Ordering::Relaxed);
                                                let total_age_drops =
                                                    atx.age_drops.load(Ordering::Relaxed);
                                                eprintln!("[esp32-ble] rx_stats generation={generation} elapsed_ms={} rx={rx:?} fragments={rx_fragments} snapshot_replaced={replacements} decode_drops={} att_payload={} audio_frames_pcm_adpcm={audio_frames:?} audio_bytes_pcm_adpcm={audio_bytes:?} mux_audio_evictions={} mux_audio_age_drops={}",
                                                    rx_at.elapsed().as_millis(), decoder.drops - decode_drops, link.payload()?,
                                                    total_evictions - evictions, total_age_drops - age_drops);
                                                audio_frames = [0; 2];
                                                audio_bytes = [0; 2];
                                                evictions = total_evictions;
                                                age_drops = total_age_drops;
                                                rx_at = Instant::now();
                                                rx = [0; 4];
                                                rx_fragments = 0;
                                                replacements = 0;
                                                decode_drops = decoder.drops;
                                            }
                                            for _ in 0..192 {
                                                let Some((channel, received, fragment)) =
                                                    link.receive()?
                                                else {
                                                    break;
                                                };
                                                rx_fragments += 1;
                                                let Some((kind, bytes)) =
                                                    decoder.receive(&fragment, received)
                                                else {
                                                    continue;
                                                };
                                                match (kind, channel) {
                                                    (1, 1) => {
                                                        let Some(bytes) = open(&r, &bytes) else {
                                                            #[cfg(target_os = "macos")]
                                                            if pairing_deadline.is_some() {
                                                                if let Ok(mut h) = shared.lock() {
                                                                    if let Some(p) = h.ble_pairing.as_mut().filter(|p| {
                                                                        p.device == r.device && p.active_generation(Some(generation))
                                                                    }) {
                                                                        p.fail_authentication();
                                                                        return Err("ble_runtime_authentication_failed".into());
                                                                    }
                                                                }
                                                            }
                                                            continue;
                                                        };
                                                        if !first_control {
                                                            first_control = true;
                                                            clock.step(RuntimeStep::ControlFrame);
                                                            runtime_step(
                                                                &shared,
                                                                &endpoint,
                                                                RuntimeStep::ControlFrame,
                                                            );
                                                        }
                                                        let traffic = Traffic::of(&bytes);
                                                        rx[traffic as usize] += 1;
                                                        let p = Packet {
                                                            endpoint: endpoint.clone(),
                                                            bytes,
                                                            at: received,
                                                        };
                                                        if traffic == Traffic::Snapshot {
                                                            replacements +=
                                                                u32::from(snapshots.push(p));
                                                        } else {
                                                            tx.try_send(p).map_err(|_| {
                                                                "ble_control_rx_overflow"
                                                            })?;
                                                        }
                                                    }
                                                    (2, 2) => {
                                                        if let Some(format) = AudioFormat::from_size(
                                                            bytes.len(),
                                                            Transport::Ble,
                                                        ) {
                                                            audio_frames[format as usize] += 1;
                                                            audio_bytes[format as usize] +=
                                                                bytes.len() as u64;
                                                        }
                                                        rx[Traffic::Audio as usize] += 1;
                                                        atx.push(Packet {
                                                            endpoint: endpoint.clone(),
                                                            bytes,
                                                            at: received,
                                                        });
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            link.wait()?;
                                        }
                                        Ok(())
                                    })();
                                    if let Err(reason) = &receive_result {
                                        if let Ok(mut failure) = writer_failure.lock() {
                                            failure.get_or_insert_with(|| reason.clone());
                                        }
                                    }
                                    alive.store(false, Ordering::SeqCst);
                                    detected = Some(Instant::now());
                                    // Synchronize with the wait predicate to avoid losing
                                    // a shutdown between checking alive and sleeping.
                                    if let Ok(_queue) = shutdown_queue.0.lock() {
                                        shutdown_queue.1.notify_one();
                                    }
                                    snapshots.clear(&endpoint);
                                    let _ = writer_thread.join();
                                    if let Ok(mut failure) = writer_failure.lock() {
                                        if let Some(e) = failure.take() {
                                            return Err(e);
                                        }
                                    }
                                    receive_result
                                })();
                                alive.store(false, Ordering::SeqCst);
                                let detected = detected.unwrap_or_else(Instant::now);
                                let recover = clock.retired(detected);
                                let retired = routes.lock().ok().and_then(|mut m| {
                                    if m.get(&r.device).is_some_and(|p| p.generation == generation)
                                    {
                                        if recover {
                                            let _ = lost_tx.send((r.device.clone(), detected));
                                        }
                                        m.remove(&r.device)
                                    } else {
                                        None
                                    }
                                });
                                let reason = result
                                    .err()
                                    .unwrap_or_else(|| "ble_runtime_disconnected".into());
                                let (depth, high, oldest) = retired
                                    .as_ref()
                                    .and_then(|route| {
                                        let q = route.send.0.lock().ok()?;
                                        let oldest = [&q.required, &q.urgent]
                                            .into_iter()
                                            .filter_map(|lane| {
                                                lane.front().map(|p| p.at.elapsed().as_millis())
                                            })
                                            .max()
                                            .unwrap_or(0);
                                        Some((q.required.len() + q.urgent.len(), q.high, oldest))
                                    })
                                    .unwrap_or_default();
                                eprintln!("[esp32-ble] first_fault generation={generation} reason={reason} depth={depth} high={high} oldest_ms={oldest}");
                                if let Ok(mut h) = shared.lock() {
                                    if let Some(p) = h.ble_pairing.as_mut().filter(|p| {
                                        p.device == r.device && p.generation == generation
                                    }) {
                                        p.error(&reason);
                                    }
                                    h.ble_status.insert(r.device.clone(), reason);
                                    if let Some(worker) = &h.ble_discovery_worker {
                                        worker.unpark();
                                    }
                                }
                            });
                        }
                    }
                }
                schedule.after_scan(Instant::now());
            }
            if let Ok(m) = all_routes.lock() {
                for r in m.values() {
                    r.alive.store(false, Ordering::SeqCst);
                }
            }
        });
        // If either UDP port fails, keep BLE alive and expose the Wi-Fi error.
        let wifi_ok = control.is_ok() && audio.is_ok();
        Self {
            control: if wifi_ok { control.ok() } else { None },
            audio: if wifi_ok { audio.ok() } else { None },
            incoming,
            incoming_snapshots,
            incoming_audio,
            routes,
            wake,
            lifetime,
        }
    }
    pub fn retry(&mut self, shared: &Arc<Mutex<HostState>>) {
        self.wake.store(true, Ordering::SeqCst);
        if let Ok(h) = shared.lock() {
            if let Some(worker) = &h.ble_discovery_worker {
                worker.unpark();
            }
        }
        if self.control.is_some() && self.audio.is_some() {
            return;
        }
        let control = bind(3335);
        let audio = bind(3333);
        if let Ok(mut h) = shared.lock() {
            h.wifi_ready = control.is_ok() && audio.is_ok();
            h.wifi_error = control
                .as_ref()
                .err()
                .or(audio.as_ref().err())
                .map(ToString::to_string);
        }
        if let (Ok(control), Ok(audio)) = (control, audio) {
            self.control = Some(control);
            self.audio = Some(audio);
        }
    }
    pub fn disable_wifi(&mut self, shared: &Arc<Mutex<HostState>>, reason: &str) {
        self.control = None;
        self.audio = None;
        if let Ok(mut h) = shared.lock() {
            h.wifi_ready = false;
            h.wifi_error = Some(reason.into());
        }
    }
    fn attempt(&self, ep: &Endpoint) -> Option<Arc<Attempt>> {
        let Endpoint::Ble { device, generation } = ep else {
            return None;
        };
        let routes = self.routes.lock().ok()?;
        routes
            .get(device)
            .filter(|r| {
                r.generation == *generation
                    && r.ready.load(Ordering::SeqCst)
                    && r.alive.load(Ordering::SeqCst)
            })
            .map(|r| r.attempt.clone())
    }

    pub(super) fn host_step(&self, shared: &Mutex<HostState>, ep: &Endpoint, step: RuntimeStep) {
        runtime_step(shared, ep, step);
        if discovery::timing() {
            if let Some(clock) = self.attempt(ep) {
                clock.step(step);
            }
        }
    }

    pub(super) fn mark_online(&self, ep: &Endpoint) {
        if let Some(clock) = self.attempt(ep) {
            clock.ready(Instant::now());
        }
    }

    pub fn active(&self, ep: &Endpoint) -> bool {
        match ep {
            Endpoint::Wifi(_) => self.control.is_some(),
            Endpoint::Ble { device, generation } => self.routes.lock().is_ok_and(|m| {
                m.get(device).is_some_and(|r| {
                    r.generation == *generation
                        && r.alive.load(Ordering::SeqCst)
                        && r.ready.load(Ordering::SeqCst)
                })
            }),
        }
    }
    pub fn close(&self, ep: &Endpoint) {
        self.close_with_reason(ep, "host_closed_endpoint");
    }

    pub fn close_with_reason(&self, ep: &Endpoint, reason: &str) {
        if let Endpoint::Ble { device, generation } = ep {
            if let Ok(m) = self.routes.lock() {
                if let Some(r) = m.get(device).filter(|r| r.generation == *generation) {
                    if let Ok(mut failure) = r.failure.lock() {
                        failure.get_or_insert_with(|| reason.into());
                    }
                    r.alive.store(false, Ordering::SeqCst);
                    r.send.1.notify_one();
                }
            }
        }
    }
    pub fn retire_with_revoke(&self, packet: &[u8], endpoint: &Endpoint) {
        if let Endpoint::Ble { device, generation } = endpoint {
            let Ok(routes) = self.routes.lock() else {
                return;
            };
            let Some(route) = routes
                .get(device)
                .filter(|route| route.generation == *generation)
            else {
                return;
            };
            route.ready.store(false, Ordering::SeqCst);
            if let Ok(mut queue) = route.send.0.lock() {
                queue.retire(packet, Instant::now());
                route.send.1.notify_one();
            } else {
                route.alive.store(false, Ordering::SeqCst);
            };
        } else {
            let _ = self.send_to(packet, endpoint.clone());
        }
    }

    pub fn grant_sent_at(&self, endpoint: &Endpoint, sequence: u32) -> Option<Instant> {
        let Endpoint::Ble { device, generation } = endpoint else {
            return None;
        };
        let routes = self.routes.lock().ok()?;
        let route = routes
            .get(device)
            .filter(|route| route.generation == *generation)?;
        let grants = route.grants.lock().ok()?;
        grants
            .iter()
            .find_map(|&(seq, at)| (seq == sequence).then_some(at))
    }

    pub fn send_to(&self, p: &[u8], ep: Endpoint) -> io::Result<usize> {
        match ep {
            Endpoint::Wifi(addr) => self
                .control
                .as_ref()
                .ok_or_else(unavailable)?
                .send_to(p, addr),
            Endpoint::Ble { device, generation } => {
                let routes = self.routes.lock().map_err(|_| unavailable())?;
                let r = routes
                    .get(&device)
                    .filter(|r| {
                        r.generation == generation
                            && r.alive.load(Ordering::SeqCst)
                            && r.ready.load(Ordering::SeqCst)
                    })
                    .ok_or_else(unavailable)?;
                r.send
                    .0
                    .lock()
                    .map_err(|_| unavailable())?
                    .push(p, Instant::now(), 32)
                    .map_err(|reason| {
                        if let Ok(mut failure) = r.failure.lock() {
                            failure.get_or_insert_with(|| reason.into());
                        }
                        r.alive.store(false, Ordering::SeqCst);
                        r.send.1.notify_one();
                        unavailable()
                    })?;
                r.send.1.notify_one();
                Ok(p.len())
            }
        }
    }
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, Endpoint, Instant)> {
        self.receive(buf, false)
    }
    pub fn recv_audio(&self, buf: &mut [u8]) -> io::Result<(usize, Endpoint)> {
        self.receive(buf, true).map(|(n, e, _)| (n, e))
    }
    fn receive(&self, buf: &mut [u8], audio: bool) -> io::Result<(usize, Endpoint, Instant)> {
        for _ in 0..128 {
            let packet = if audio {
                self.incoming_audio.pop()
            } else {
                self.incoming
                    .try_recv()
                    .ok()
                    .or_else(|| self.incoming_snapshots.pop())
            };
            let Some(p) = packet else { break };
            if !self.active(&p.endpoint) || p.bytes.len() > buf.len() {
                continue;
            }
            let replaceable = audio || Traffic::of(&p.bytes) == Traffic::Snapshot;
            if p.at.elapsed()
                >= if replaceable {
                    Duration::from_millis(100)
                } else {
                    QUEUE_AGE
                }
            {
                if audio {
                    self.incoming_audio
                        .age_drops
                        .fetch_add(1, Ordering::Relaxed);
                }
                if !replaceable {
                    self.close_with_reason(&p.endpoint, "ble_control_rx_queue_deadline");
                }
                continue;
            }
            buf[..p.bytes.len()].copy_from_slice(&p.bytes);
            return Ok((p.bytes.len(), p.endpoint, p.at));
        }
        let s = if audio { &self.audio } else { &self.control };
        if let Some(s) = s {
            for _ in 0..64 {
                match s.recv_from(buf) {
                    Ok((n, source))
                        if source.is_ipv4() && source.port() == if audio { 3336 } else { 3334 } =>
                    {
                        return Ok((
                            n,
                            Endpoint::Wifi(if audio {
                                SocketAddr::new(source.ip(), 3334)
                            } else {
                                source
                            }),
                            Instant::now(),
                        ))
                    }
                    Ok(_) => continue,
                    Err(e) => return Err(e),
                }
            }
        }
        Err(io::ErrorKind::WouldBlock.into())
    }
}
fn unavailable() -> io::Error {
    io::ErrorKind::NotConnected.into()
}
fn bind(port: u16) -> io::Result<UdpSocket> {
    let s = UdpSocket::bind(("0.0.0.0", port))?;
    s.set_nonblocking(true)?;
    Ok(s)
}
impl Drop for Mux {
    fn drop(&mut self) {
        self.lifetime.store(false, Ordering::SeqCst);
        if let Ok(m) = self.routes.lock() {
            for r in m.values() {
                r.alive.store(false, Ordering::SeqCst);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn authentication_failure_retires_the_current_pairing_generation() {
        let mut pairing = RuntimePairing::new("AABBCCDDEEFF".into());
        pairing.generation = 13;
        pairing.link_alive = Some(Arc::new(AtomicBool::new(true)));
        assert!(pairing.active_generation(Some(13)));
        assert!(!pairing.active_generation(Some(12)));
        pairing.fail_authentication();
        assert!(!pairing.active_generation(Some(13)));
        assert_eq!(
            pairing.terminal_error,
            Some("ble_runtime_authentication_failed")
        );
        assert_eq!(pairing.deadline - pairing.began, BLE_PAIRING_WINDOW);
    }

    #[test]
    fn runtime_domain_binds_pair_transport_and_role() {
        let r = Record {
            transport: Transport::Ble,
            device: "AABBCCDDEEFF".into(),
            pair_id: "1".repeat(32),
            key: vec![3; 32],
            ssid: String::new(),
            name: String::new(),
            state: super::super::store::PairState::Paired,
        };
        let p = b"P6|B|AABBCCDDEEFF|0011223344556677";
        let s = seal(&r, p).unwrap();
        assert_eq!(open(&r, &s), Some(p.to_vec()));
        assert!(open(&r, p).is_none());
        let mut other = r.clone();
        other.pair_id = "2".repeat(32);
        assert!(open(&other, &s).is_none());
        assert!(open(&r, &s[..s.len() - 1]).is_none());
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    fn isolated() -> (
        Mux,
        mpsc::SyncSender<Packet>,
        AudioInbox,
        Outbound,
        Endpoint,
    ) {
        let (ct, cr) = mpsc::sync_channel(4);
        let ar = AudioInbox::default();
        let at = ar.clone();
        let receive = Outbound::default();
        let endpoint = Endpoint::Ble {
            device: "AABBCCDDEEFF".into(),
            generation: 5,
        };
        let routes = Arc::new(Mutex::new(HashMap::from([(
            "AABBCCDDEEFF".into(),
            Route {
                generation: 5,
                attempt: Arc::new(Window::new(Instant::now(), "initial").start(Instant::now(), 5)),
                send: receive.clone(),
                failure: Arc::default(),
                grants: GrantSends::default(),
                alive: Arc::new(AtomicBool::new(true)),
                ready: Arc::new(AtomicBool::new(true)),
            },
        )])));
        (
            Mux {
                control: None,
                audio: None,
                incoming: cr,
                incoming_snapshots: SnapshotInbox::default(),
                incoming_audio: ar,
                routes,
                wake: Arc::new(AtomicBool::new(false)),
                lifetime: Arc::new(AtomicBool::new(true)),
            },
            ct,
            at,
            receive,
            endpoint,
        )
    }
    #[test]
    fn repeated_ble_retirement_ignores_wifi_and_stale_generations() {
        let (mux, tx, _audio, _, _) = isolated();
        let mut buf = [0; 64];
        let device = "AABBCCDDEEFF".to_string();
        for generation in 1..=100 {
            let endpoint = Endpoint::Ble {
                device: device.clone(),
                generation,
            };
            let stale = Endpoint::Ble {
                device: device.clone(),
                generation: generation - 1,
            };
            let now = Instant::now();
            let clock = Arc::new(Window::new(now, "reconnect").start(now, generation));
            {
                let mut routes = mux.routes.lock().unwrap();
                let r = routes.get_mut(&device).unwrap();
                r.generation = generation;
                r.attempt = clock.clone();
                r.alive = Arc::new(AtomicBool::new(true));
                r.ready.store(false, Ordering::SeqCst);
                r.failure = Arc::default();
            }
            mux.mark_online(&endpoint);
            mux.mark_online(&Endpoint::Wifi("127.0.0.1:3334".parse().unwrap()));
            assert!(mux.attempt(&endpoint).is_none());
            mux.routes
                .lock()
                .unwrap()
                .get(&device)
                .unwrap()
                .ready
                .store(true, Ordering::SeqCst);
            mux.mark_online(&stale);
            mux.close(&stale);
            assert!(mux.active(&endpoint));
            assert!(!clock.is_online());
            for (source, byte) in [(stale, 0), (endpoint.clone(), 1), (endpoint.clone(), 2)] {
                tx.try_send(Packet {
                    endpoint: source,
                    at: now,
                    bytes: vec![byte],
                })
                .unwrap();
            }
            for expected in [1, 2] {
                let (n, source, _) = mux.recv_from(&mut buf).unwrap();
                assert_eq!((n, source, buf[0]), (1, endpoint.clone(), expected));
            }
            mux.mark_online(&endpoint);
            mux.close(&endpoint);
            assert!(clock.retired(Instant::now()));
            assert!(!mux.active(&endpoint));
            assert!(mux.recv_from(&mut buf).is_err());
        }
    }

    #[test]
    fn required_lane_survives_urgent_bursts_and_exact_retries_coalesce() {
        let mut queue = OutboundQueue::default();
        let now = Instant::now();
        queue.push(b"X1|U|handshake", now, 4).unwrap();
        for packet in [b"X1|A|1", b"X1|A|1", b"X1|A|2", b"X1|A|3", b"X1|A|4"] {
            queue.push(packet, now, 4).unwrap();
        }
        assert!(queue.push(b"X1|A|5", now, 4).is_err());
        let order: Vec<_> = (0..5)
            .map(|_| queue.pop(now).unwrap().unwrap().bytes)
            .collect();
        assert_eq!(
            order,
            [
                b"X1|A|1".as_slice(),
                b"X1|A|2",
                b"X1|A|3",
                b"X1|U|handshake",
                b"X1|A|4"
            ]
        );
        queue.push(b"X1|A|6", now, 4).unwrap();
        assert!(matches!(
            queue.pop(now + QUEUE_AGE),
            Err("ble_control_queue_deadline")
        ));
        queue.retire(b"X1|G|revoke", now + QUEUE_AGE);
        let terminal = queue.pop(now + QUEUE_AGE).unwrap().unwrap();
        assert!(terminal.terminal);
        assert_eq!(terminal.bytes, b"X1|G|revoke");
        assert!(queue.pop(now + QUEUE_AGE).unwrap().is_none());
    }

    #[test]
    fn periodic_snapshots_are_latest_only_and_isolated_by_generation() {
        let (mux, _, _, _, endpoint) = isolated();
        let old = Endpoint::Ble {
            device: "AABBCCDDEEFF".into(),
            generation: 4,
        };
        let now = Instant::now();
        for (endpoint, seq, replaced) in [
            (endpoint.clone(), b'1', false),
            (old, b'2', false),
            (endpoint.clone(), b'3', true),
        ] {
            let mut bytes = b"X1|E|device|dn|hn|seq|BUTTON_SAMPLE:0:50:0|".to_vec();
            bytes.push(seq);
            assert_eq!(
                mux.incoming_snapshots.push(Packet {
                    endpoint,
                    bytes,
                    at: now
                }),
                replaced
            );
        }
        let mut buf = [0; 80];
        let (n, source, _) = mux.recv_from(&mut buf).unwrap();
        assert_eq!(source, endpoint);
        assert_eq!(buf[n - 1], b'3');
        assert!(mux.recv_from(&mut buf).is_err());
        assert!(mux.active(&endpoint));
    }

    #[test]
    fn pending_ble_route_carries_no_control_until_gatt_is_ready() {
        let (mux, tx, _, _, endpoint) = isolated();
        let ready = mux.routes.lock().unwrap()["AABBCCDDEEFF"].ready.clone();
        ready.store(false, Ordering::SeqCst);
        assert!(!mux.active(&endpoint));
        assert!(mux.send_to(b"control", endpoint.clone()).is_err());
        tx.try_send(Packet {
            endpoint: endpoint.clone(),
            bytes: vec![42],
            at: Instant::now(),
        })
        .unwrap();
        assert!(mux.recv_from(&mut [0; 1]).is_err());
        ready.store(true, Ordering::SeqCst);
        assert!(mux.active(&endpoint));
    }
    #[test]
    fn unavailable_udp_does_not_block_ble_and_old_generations_are_discarded() {
        let (mux, ct, at, receive, endpoint) = isolated();
        let bytes = b"signed-control".to_vec();
        let mut buf = [0; 1024];
        ct.try_send(Packet {
            endpoint: Endpoint::Ble {
                device: "AABBCCDDEEFF".into(),
                generation: 4,
            },
            bytes: bytes.clone(),
            at: Instant::now(),
        })
        .unwrap();
        ct.try_send(Packet {
            endpoint: endpoint.clone(),
            bytes: bytes.clone(),
            at: Instant::now(),
        })
        .unwrap();
        let (n, source, _) = mux.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], bytes);
        assert_eq!(source, endpoint);
        mux.send_to(&bytes, endpoint.clone()).unwrap();
        assert_eq!(
            receive
                .0
                .lock()
                .unwrap()
                .pop(Instant::now())
                .unwrap()
                .unwrap()
                .bytes,
            bytes
        );
        at.push(Packet {
            endpoint: endpoint.clone(),
            bytes: vec![8; 688],
            at: Instant::now(),
        });
        mux.close(&endpoint);
        assert!(mux.recv_audio(&mut buf).is_err());
        assert!(!mux.active(&endpoint));
    }
    #[test]
    fn control_overflow_closes_link_and_never_changes_another_transport() {
        let (mux, _ct, _at, _receive, endpoint) = isolated();
        for n in 0..32 {
            mux.send_to(&[n], endpoint.clone()).unwrap();
        }
        assert!(mux.send_to(b"overflow", endpoint.clone()).is_err());
        assert!(!mux.active(&endpoint));
        assert!(mux
            .send_to(b"wifi", Endpoint::Wifi("127.0.0.1:3334".parse().unwrap()))
            .is_err());
    }
}
