//! Native transports terminate at this boundary; the Host state machine is shared.
use super::{
    ble,
    ble_frame::{self, Decoder},
    host::HostState,
    store::{Record, Transport},
    wire::*,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
#[derive(Clone, Debug, PartialEq, Eq)]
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

struct Route {
    generation: u64,
    send: SyncSender<Vec<u8>>,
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
struct AudioInbox(Arc<Mutex<VecDeque<Packet>>>);
impl AudioInbox {
    fn push(&self, p: Packet) {
        if let Ok(mut q) = self.0.lock() {
            if q.len() >= 4 {
                q.pop_front();
            }
            q.push_back(p);
        }
    }
    fn pop(&self) -> Option<Packet> {
        self.0.lock().ok()?.pop_front()
    }
}
pub struct Mux {
    control: Option<UdpSocket>,
    audio: Option<UdpSocket>,
    incoming: Receiver<Packet>,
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
            let mut priority = None;
            let mut retry_candidate_at = Instant::now();
            let mut delay = 5u64;
            let mut next = Instant::now();
            while !stop.load(Ordering::SeqCst) && manager_lifetime.load(Ordering::SeqCst) {
                if manager_wake.swap(false, Ordering::SeqCst) {
                    next = Instant::now();
                    delay = 5;
                }
                let focus = || {
                    shared.lock().ok().and_then(|h| {
                        h.ble_pairing
                            .as_ref()
                            .filter(|p| {
                                p.deadline > Instant::now() && h.records.contains_key(&p.device)
                            })
                            .map(|p| (p.device.clone(), p.deadline))
                    })
                };
                let pairing = focus();
                if pairing != priority {
                    priority = pairing.clone();
                    retry_candidate_at = Instant::now();
                    next = retry_candidate_at;
                    delay = 5;
                }
                let candidate_missing = pairing
                    .as_ref()
                    .is_some_and(|(id, _)| !all_routes.lock().is_ok_and(|m| m.contains_key(id)));
                let next_scan = if candidate_missing {
                    retry_candidate_at
                } else {
                    next
                };
                if Instant::now() < next_scan || ble::ENROLLING.load(Ordering::SeqCst) {
                    thread::park_timeout(Duration::from_millis(100));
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
                if let Ok(mut routes) = all_routes.lock() {
                    for (id, route) in routes.iter_mut() {
                        if !records.iter().any(|record| &record.device == id) {
                            route.alive.store(false, Ordering::SeqCst);
                        }
                    }
                }
                if records.is_empty() {
                    thread::park_timeout(Duration::from_millis(100));
                    next = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                if records
                    .iter()
                    .all(|r| all_routes.lock().is_ok_and(|m| m.contains_key(&r.device)))
                {
                    next = Instant::now() + Duration::from_secs(1);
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
                let targets = ble::runtime_scan(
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
                if candidate.is_some() {
                    retry_candidate_at = Instant::now() + Duration::from_millis(300);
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
                        for r in records {
                            if stop.load(Ordering::SeqCst) || ble::ENROLLING.load(Ordering::SeqCst)
                            {
                                break;
                            }
                            if candidate.is_some_and(|(id, _)| id != &r.device) {
                                continue;
                            }
                            if all_routes.lock().is_ok_and(|m| m.contains_key(&r.device)) {
                                continue;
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
                            let alive = Arc::new(AtomicBool::new(true));
                            let mut target = matching[0].clone();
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
                                        p.report(RuntimeStep::Advertisement);
                                    }
                                }
                            }
                            let pairing_deadline = candidate.map(|(_, deadline)| *deadline);
                            let (send, receive) = mpsc::sync_channel::<Vec<u8>>(64);
                            let ready = Arc::new(AtomicBool::new(false));
                            if let Ok(mut m) = all_routes.lock() {
                                m.insert(
                                    r.device.clone(),
                                    Route {
                                        generation,
                                        send,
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
                                                h.records
                                                    .get(&r.device)
                                                    .is_some_and(|n| n.pair_id == r.pair_id)
                                                    && h.ble_pairing.as_ref().is_none_or(|p| {
                                                        p.device == r.device
                                                            || p.deadline <= Instant::now()
                                                            || routes.lock().is_ok_and(|m| {
                                                                m.get(&p.device).is_some_and(
                                                                    |route| {
                                                                        route
                                                                            .ready
                                                                            .load(Ordering::SeqCst)
                                                                    },
                                                                )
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
                                        runtime_step(&shared, &endpoint, RuntimeStep::Connecting);
                                        let step = |step| runtime_step(&shared, &endpoint, step);
                                        let result =
                                            ble::RuntimeLink::connect(&target, &active, &step);
                                        drop(guard);
                                        result?
                                    };
                                    let payload = link.payload()?.clamp(20, 512);
                                    let writer = link.writer()?;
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
                                    let writer_failure = Arc::new(Mutex::new(None::<String>));
                                    let failure = writer_failure.clone();
                                    let writer_thread = thread::spawn(move || {
                                        let result = (|| -> Result<(), String> {
                                            let _apartment = ble::Apartment::enter()?;
                                            let mut id = 0u32;
                                            while !writer_stop.load(Ordering::SeqCst)
                                                && writer_lifetime.load(Ordering::SeqCst)
                                                && writer_alive.load(Ordering::SeqCst)
                                            {
                                                let p = match receive
                                                    .recv_timeout(Duration::from_millis(100))
                                                {
                                                    Ok(p) => p,
                                                    Err(mpsc::RecvTimeoutError::Timeout) => {
                                                        continue
                                                    }
                                                    Err(_) => break,
                                                };
                                                id = id
                                                    .checked_add(1)
                                                    .ok_or("ble_frame_id_exhausted")?;
                                                let sealed = seal(&writer_record, &p)
                                                    .ok_or("ble_control_encode")?;
                                                let payload = writer.payload()?.clamp(20, 512);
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
                                                    writer.write(&fragment)?;
                                                }
                                            }
                                            Ok(())
                                        })();
                                        if let Err(e) = result {
                                            if let Ok(mut f) = failure.lock() {
                                                *f = Some(e);
                                            }
                                        }
                                        writer_alive.store(false, Ordering::SeqCst);
                                    });
                                    let mut decoder = Decoder::default();
                                    let mut first_control = false;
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
                                            for _ in 0..192 {
                                                let Some((channel, fragment)) = link.receive()?
                                                else {
                                                    break;
                                                };
                                                let Some((kind, bytes)) =
                                                    decoder.receive(&fragment, Instant::now())
                                                else {
                                                    continue;
                                                };
                                                match (kind, channel) {
                                                    (1, 1) => {
                                                        let Some(bytes) = open(&r, &bytes) else {
                                                            continue;
                                                        };
                                                        if !first_control {
                                                            first_control = true;
                                                            runtime_step(
                                                                &shared,
                                                                &endpoint,
                                                                RuntimeStep::ControlFrame,
                                                            );
                                                        }
                                                        tx.try_send(Packet {
                                                            endpoint: endpoint.clone(),
                                                            bytes,
                                                            at: Instant::now(),
                                                        })
                                                        .map_err(|_| "ble_control_queue_overflow")?;
                                                    }
                                                    (2, 2) => atx.push(Packet {
                                                        endpoint: endpoint.clone(),
                                                        bytes,
                                                        at: Instant::now(),
                                                    }),
                                                    _ => {}
                                                }
                                            }
                                            thread::sleep(Duration::from_millis(2));
                                        }
                                        Ok(())
                                    })();
                                    alive.store(false, Ordering::SeqCst);
                                    let _ = writer_thread.join();
                                    if let Ok(mut failure) = writer_failure.lock() {
                                        if let Some(e) = failure.take() {
                                            return Err(e);
                                        }
                                    }
                                    receive_result
                                })();
                                alive.store(false, Ordering::SeqCst);
                                if let Ok(mut m) = routes.lock() {
                                    if m.get(&r.device).is_some_and(|p| p.generation == generation)
                                    {
                                        m.remove(&r.device);
                                    }
                                }
                                if let Ok(mut h) = shared.lock() {
                                    let reason = result
                                        .err()
                                        .unwrap_or_else(|| "ble_runtime_disconnected".into());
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
                next = Instant::now() + Duration::from_secs(delay);
                delay = (delay + 5).min(30);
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
        if let Endpoint::Ble { device, generation } = ep {
            if let Ok(m) = self.routes.lock() {
                if let Some(r) = m.get(device).filter(|r| r.generation == *generation) {
                    r.alive.store(false, Ordering::SeqCst);
                }
            }
        }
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
                r.send.try_send(p.to_vec()).map_err(|_| {
                    r.alive.store(false, Ordering::SeqCst);
                    unavailable()
                })?;
                Ok(p.len())
            }
        }
    }
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, Endpoint)> {
        self.receive(buf, false)
    }
    pub fn recv_audio(&self, buf: &mut [u8]) -> io::Result<(usize, Endpoint)> {
        self.receive(buf, true)
    }
    fn receive(&self, buf: &mut [u8], audio: bool) -> io::Result<(usize, Endpoint)> {
        for _ in 0..128 {
            let packet = if audio {
                self.incoming_audio.pop()
            } else {
                self.incoming.try_recv().ok()
            };
            let Some(p) = packet else { break };
            if !self.active(&p.endpoint)
                || p.at.elapsed() > Duration::from_millis(if audio { 100 } else { 1200 })
                || p.bytes.len() > buf.len()
            {
                continue;
            }
            buf[..p.bytes.len()].copy_from_slice(&p.bytes);
            return Ok((p.bytes.len(), p.endpoint));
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
        SyncSender<Packet>,
        AudioInbox,
        Receiver<Vec<u8>>,
        Endpoint,
    ) {
        let (ct, cr) = mpsc::sync_channel(4);
        let ar = AudioInbox::default();
        let at = ar.clone();
        let (send, receive) = mpsc::sync_channel(1);
        let endpoint = Endpoint::Ble {
            device: "AABBCCDDEEFF".into(),
            generation: 5,
        };
        let routes = Arc::new(Mutex::new(HashMap::from([(
            "AABBCCDDEEFF".into(),
            Route {
                generation: 5,
                send,
                alive: Arc::new(AtomicBool::new(true)),
                ready: Arc::new(AtomicBool::new(true)),
            },
        )])));
        (
            Mux {
                control: None,
                audio: None,
                incoming: cr,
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
        let (n, source) = mux.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], bytes);
        assert_eq!(source, endpoint);
        mux.send_to(&bytes, endpoint.clone()).unwrap();
        assert_eq!(receive.recv().unwrap(), bytes);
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
        mux.send_to(b"one", endpoint.clone()).unwrap();
        assert!(mux.send_to(b"two", endpoint.clone()).is_err());
        assert!(!mux.active(&endpoint));
        assert!(mux
            .send_to(b"wifi", Endpoint::Wifi("127.0.0.1:3334".parse().unwrap()))
            .is_err());
    }
}
