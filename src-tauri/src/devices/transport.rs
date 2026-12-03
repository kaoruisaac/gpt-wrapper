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
struct Route {
    generation: u64,
    send: SyncSender<Vec<u8>>,
    alive: Arc<AtomicBool>,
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
            let mut delay = 5u64;
            let mut next = Instant::now();
            while !stop.load(Ordering::SeqCst) && manager_lifetime.load(Ordering::SeqCst) {
                if manager_wake.swap(false, Ordering::SeqCst) {
                    next = Instant::now();
                    delay = 5;
                }
                if Instant::now() < next || ble::ENROLLING.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let records = shared
                    .lock()
                    .map(|h| {
                        h.records
                            .values()
                            .filter(|r| {
                                r.transport == Transport::Ble
                                    && r.state != super::store::PairState::Quarantined
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if let Ok(mut routes) = all_routes.lock() {
                    routes.retain(|id, r| {
                        let keep = r.alive.load(Ordering::SeqCst)
                            && records.iter().any(|p| &p.device == id);
                        if !keep {
                            r.alive.store(false, Ordering::SeqCst);
                        }
                        keep
                    });
                }
                if records.is_empty() {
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
                let targets = ble::runtime_scan();
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match targets {
                    Err(e) => {
                        if let Ok(mut h) = shared.lock() {
                            h.ble_error = Some(e);
                        }
                    }
                    Ok(targets) => {
                        for r in records {
                            if stop.load(Ordering::SeqCst) || ble::ENROLLING.load(Ordering::SeqCst)
                            {
                                break;
                            }
                            if all_routes.lock().is_ok_and(|m| m.contains_key(&r.device)) {
                                continue;
                            }
                            // Name is only a bounded candidate filter; signed pair-key proof authenticates it.
                            let name = format!("GPTW_BLE_{}", &r.device[6..]);
                            let Some(target) = targets.iter().find(|t| t.name == name).cloned()
                            else {
                                continue;
                            };
                            static GENERATION: AtomicU64 = AtomicU64::new(1);
                            let generation = GENERATION.fetch_add(1, Ordering::SeqCst);
                            let (send, receive) = mpsc::sync_channel::<Vec<u8>>(64);
                            let alive = Arc::new(AtomicBool::new(true));
                            if let Ok(mut m) = all_routes.lock() {
                                m.insert(
                                    r.device.clone(),
                                    Route {
                                        generation,
                                        send,
                                        alive: alive.clone(),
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
                                    let link = {
                                        let _discovery = ble::DISCOVERY
                                            .lock()
                                            .map_err(|_| "ble_discovery_lock")?;
                                        if ble::ENROLLING.load(Ordering::SeqCst)
                                            || stop.load(Ordering::SeqCst)
                                        {
                                            return Ok(());
                                        }
                                        ble::RuntimeLink::connect(&target, &|| {
                                            !stop.load(Ordering::SeqCst)
                                                && lifetime.load(Ordering::SeqCst)
                                                && alive.load(Ordering::SeqCst)
                                        })?
                                    };
                                    let payload = link.payload()?.clamp(20, 512);
                                    if let Ok(mut h) = shared.lock() {
                                        h.ble_error = None;
                                        h.ble_status.insert(
                                            r.device.clone(),
                                            format!("GATT subscribed; ATT payload {payload}"),
                                        );
                                    }
                                    let endpoint = Endpoint::Ble {
                                        device: r.device.clone(),
                                        generation,
                                    };
                                    let writer = link.writer()?;
                                    let writer_alive = alive.clone();
                                    let writer_stop = stop.clone();
                                    let writer_lifetime = lifetime.clone();
                                    let writer_record = r.clone();
                                    let writer_failure = Arc::new(Mutex::new(None::<String>));
                                    let failure = writer_failure.clone();
                                    thread::spawn(move || {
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
                                        for _ in 0..192 {
                                            let Some((channel, p)) = link.receive()? else {
                                                break;
                                            };
                                            if let Some((kind, bytes)) =
                                                decoder.receive(&p, Instant::now())
                                            {
                                                if kind != channel {
                                                    continue;
                                                }
                                                if kind == 1 {
                                                    if let Some(bytes) = open(&r, &bytes) {
                                                        tx.try_send(Packet {
                                                            endpoint: endpoint.clone(),
                                                            bytes,
                                                            at: Instant::now(),
                                                        })
                                                        .map_err(|_| "ble_control_queue_overflow")?;
                                                    }
                                                } else {
                                                    atx.push(Packet {
                                                        endpoint: endpoint.clone(),
                                                        bytes,
                                                        at: Instant::now(),
                                                    });
                                                }
                                            }
                                        }
                                        thread::sleep(Duration::from_millis(2));
                                    }
                                    if let Ok(mut failure) = writer_failure.lock() {
                                        if let Some(e) = failure.take() {
                                            return Err(e);
                                        }
                                    }
                                    Ok(())
                                })();
                                alive.store(false, Ordering::SeqCst);
                                if let Ok(mut m) = routes.lock() {
                                    if m.get(&r.device).is_some_and(|p| p.generation == generation)
                                    {
                                        m.remove(&r.device);
                                    }
                                }
                                if let Ok(mut h) = shared.lock() {
                                    h.ble_status.insert(
                                        r.device.clone(),
                                        result.err().unwrap_or_else(|| "Disconnected".into()),
                                    );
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
                m.get(device)
                    .is_some_and(|r| r.generation == *generation && r.alive.load(Ordering::SeqCst))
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
                    .filter(|r| r.generation == generation && r.alive.load(Ordering::SeqCst))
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
