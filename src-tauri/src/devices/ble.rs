use super::wire::*;
use aes::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

#[cfg(windows)]
#[path = "ble_windows.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "ble_macos.rs"]
mod native;
pub(super) use native::{runtime_scan, RuntimeLink};
pub use native::{Apartment, Target};
// Keep operator choice and physical confirmation out of automatic-stage latency.
fn setup_stage<T>(
    stage: &'static str,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let at = std::time::Instant::now();
    let result = action();
    if super::transport::timing_enabled() {
        eprintln!(
            "[ble-setup] stage={stage} ok={} elapsed_ms={}",
            result.is_ok(),
            at.elapsed().as_millis()
        );
    }
    result
}

pub fn scan() -> Result<Vec<Target>, String> {
    setup_stage("scan", native::scan)
}

pub(super) static DISCOVERY: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub(super) static ENROLLING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// Only called with observations eligible under the platform's regular
// service/identity checks. None means the caller needs the full window.
fn scan_complete(expected: Option<&str>, eligible: Option<&str>) -> bool {
    expected.is_some() && expected == eligible
}

pub(super) type ReceivedFragment = (u8, std::time::Instant, Vec<u8>);

#[derive(Clone, Copy)]
pub(super) enum NotificationFault {
    Bounds = 1,
    Overflow,
    #[cfg(windows)]
    Read,
    Disconnected = 4,
}

pub(super) struct Inbox {
    wake: std::sync::mpsc::Receiver<()>,
    control: std::sync::mpsc::Receiver<(std::time::Instant, Vec<u8>)>,
    audio:
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(std::time::Instant, Vec<u8>)>>>,
    failed: std::sync::Arc<std::sync::atomic::AtomicU8>,
}
#[derive(Clone)]
pub(super) struct Notifications {
    wake: std::sync::mpsc::SyncSender<()>,
    control: std::sync::mpsc::SyncSender<(std::time::Instant, Vec<u8>)>,
    audio:
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(std::time::Instant, Vec<u8>)>>>,
    failed: std::sync::Arc<std::sync::atomic::AtomicU8>,
}
impl Inbox {
    pub fn new() -> (Self, Notifications) {
        let (signal, wake) = std::sync::mpsc::sync_channel(1);
        let (ct, control) = std::sync::mpsc::sync_channel(128);
        let audio = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        (
            Self {
                wake,
                control,
                audio: audio.clone(),
                failed: failed.clone(),
            },
            Notifications {
                wake: signal,
                control: ct,
                audio,
                failed,
            },
        )
    }
    // Only hints coalesce. Both queues and the sticky first fault remain
    // authoritative. Preserve the existing poll bound for native status and
    // host-side cancellation when there is no callback.
    fn wait(&self) -> Result<(), String> {
        use std::sync::mpsc::RecvTimeoutError;
        match self.wake.recv_timeout(std::time::Duration::from_millis(2)) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => Ok(()),
            Err(RecvTimeoutError::Disconnected) => Err("ble_runtime_disconnected".into()),
        }
    }

    pub fn receive(&self) -> Result<Option<ReceivedFragment>, String> {
        let fault = match self.failed.load(std::sync::atomic::Ordering::SeqCst) {
            0 => None,
            1 => Some("ble_notification_bounds"),
            2 => Some("ble_notification_overflow"),
            3 => Some("ble_notification_read"),
            _ => Some("ble_runtime_disconnected"),
        };
        if let Some(reason) = fault {
            return Err(reason.into());
        }
        if let Ok((at, p)) = self.control.try_recv() {
            if at.elapsed() >= std::time::Duration::from_millis(400) {
                return Err("ble_control_notification_stale".into());
            }
            return Ok(Some((1, at, p)));
        }
        let mut audio = self.audio.lock().map_err(|_| "ble_audio_queue_lock")?;
        while let Some((at, p)) = audio.pop_front() {
            if at.elapsed() < std::time::Duration::from_millis(100) {
                return Ok(Some((2, at, p)));
            }
        }
        Ok(None)
    }
}
impl Notifications {
    pub fn push(&self, kind: u8, bytes: Vec<u8>) {
        if bytes.len() > 512 {
            self.fail(NotificationFault::Bounds);
            return;
        }
        if kind == 1 {
            if self
                .control
                .try_send((std::time::Instant::now(), bytes))
                .is_err()
            {
                self.fail(NotificationFault::Overflow);
            }
        } else {
            if let Ok(mut queue) = self.audio.lock() {
                if queue.len() >= 128 {
                    queue.pop_front();
                }
                queue.push_back((std::time::Instant::now(), bytes));
            }
        }
        let _ = self.wake.try_send(());
    }
    pub fn fail(&self, reason: NotificationFault) {
        use std::sync::atomic::Ordering::SeqCst;
        let _ = self
            .failed
            .compare_exchange(0, reason as u8, SeqCst, SeqCst);
        let _ = self.wake.try_send(());
    }
}

type Cipher = ctr::Ctr128BE<aes::Aes256>;
// Shared prototype PoP is an explicitly accepted personal-use tradeoff.
const POP: &[u8] = b"24681357";

pub struct Link {
    transport: Option<native::Transport>,
    cipher: Option<Cipher>,
    id: u32,
    pub tx: Option<String>,
}

impl Link {
    pub fn usable(&self) -> bool {
        self.cipher.is_some()
    }

    pub fn connect(target: &Target) -> Result<Self, String> {
        let _discovery = setup_stage("queue", || {
            DISCOVERY.lock().map_err(|_| "ble_discovery_lock".into())
        })?;
        ENROLLING.store(true, std::sync::atomic::Ordering::SeqCst);
        let transport = setup_stage("open", || native::Transport::connect(target))
            .inspect_err(|_| ENROLLING.store(false, std::sync::atomic::Ordering::SeqCst))?;
        // Never retry a failed handshake on the same connection.
        let cipher = setup_stage("handshake", || {
            negotiate(
                |data| transport.exchange("prov-session", data),
                random::<32>(),
            )
        })
        .inspect_err(|_| ENROLLING.store(false, std::sync::atomic::Ordering::SeqCst))?;
        Ok(Self {
            transport: Some(transport),
            cipher: Some(cipher),
            id: 0,
            tx: None,
        })
    }

    pub fn encrypted(&mut self, ep: &str, mut data: Vec<u8>) -> Result<Vec<u8>, String> {
        self.cipher
            .as_mut()
            .ok_or("security_closed")?
            .apply_keystream(&mut data);
        // Any error consumes the session. Never replay CTR ciphertext.
        let response = self
            .transport
            .as_ref()
            .ok_or("ble_disconnected")?
            .exchange(ep, &data);
        data.zeroize();
        match response {
            Ok(mut r) => {
                self.cipher
                    .as_mut()
                    .ok_or("security_closed")?
                    .apply_keystream(&mut r);
                Ok(r)
            }
            Err(e) => {
                self.cipher = None;
                Err(e)
            }
        }
    }
    pub fn setup(
        &mut self,
        op: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.id = self
            .id
            .checked_add(1)
            .filter(|x| *x < 0xffff_fffe)
            .ok_or("session_request_limit")?;
        let mut encoded = serde_json::to_vec(
            &serde_json::json!({"v":1,"id":self.id,"op":op,"tx":self.tx,"args":args}),
        )
        .map_err(|_| "setup_encode")?;
        if encoded.len() > 2048 {
            encoded.zeroize();
            return Err("setup_length".into());
        }
        let mut raw = self
            .encrypted("gptw-setup", encoded)
            .map_err(|reason| format!("{reason}_op_{op}"))?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&raw).map_err(|_| "setup_decode");
        raw.zeroize();
        let r = parsed?;
        if r["v"] != 1 || r["id"] != self.id {
            return Err("setup_response_identity".into());
        }
        if !matches!(op, "BEGIN" | "HELLO") && r["tx"].as_str() != self.tx.as_deref() {
            return Err("setup_transaction_mismatch".into());
        }
        if r["result"] == "REJECTED" {
            return Err("setup_rejected".into());
        }
        Ok(r)
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.transport.take();
        ENROLLING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn negotiate(
    mut exchange: impl FnMut(&[u8]) -> Result<Vec<u8>, String>,
    mut secret_bytes: [u8; 32],
) -> Result<Cipher, String> {
    let secret = StaticSecret::from(secret_bytes);
    secret_bytes.zeroize();
    let public = PublicKey::from(&secret);
    let request = [
        num(2, 1),
        blob(11, &message(0, 20, &blob(1, public.as_bytes()))),
    ]
    .concat();
    let response = exchange(&request)?;
    if number(&response, 2)? != 1 {
        return Err("security_scheme".into());
    }

    let payload = bytes(&response, 11)?;
    if number(payload, 1)? != 1 {
        return Err("security_response_type".into());
    }
    let reply = bytes(payload, 21)?;
    if number(reply, 1)? != 0 {
        return Err("security_rejected".into());
    }
    let peer: [u8; 32] = bytes(reply, 2)?
        .try_into()
        .map_err(|_| "security_key_size")?;
    let iv: [u8; 16] = bytes(reply, 3)?
        .try_into()
        .map_err(|_| "security_iv_size")?;
    let shared = secret.diffie_hellman(&PublicKey::from(peer));
    if !shared.was_contributory() {
        return Err("security_low_order_key".into());
    }
    let mut key = shared.to_bytes();
    let digest = Sha256::digest(POP);
    for (a, b) in key.iter_mut().zip(digest) {
        *a ^= b;
    }
    let mut cipher = Cipher::new((&key).into(), (&iv).into());
    key.zeroize();
    let mut proof = peer;
    cipher.apply_keystream(&mut proof);
    let request = [num(2, 1), blob(11, &message(2, 22, &blob(2, &proof)))].concat();
    let response = exchange(&request)?;
    if number(&response, 2)? != 1 {
        return Err("security_scheme".into());
    }
    let payload = bytes(&response, 11)?;
    if number(payload, 1)? != 3 {
        return Err("security_response_type".into());
    }
    let reply = bytes(payload, 23)?;
    if number(reply, 1)? != 0 {
        return Err("security_rejected".into());
    }
    let mut proof = bytes(reply, 3)?.to_vec();
    cipher.apply_keystream(&mut proof);
    if proof != public.as_bytes() {
        return Err("security_device_proof".into());
    }
    Ok(cipher)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notification_bursts_and_faults_reach_the_reader() {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        let (inbox, notify) = Inbox::new();
        let (trigger, send) = std::sync::mpsc::sync_channel(1);
        let producer = thread::spawn(move || {
            for seq in 0..100u8 {
                send.recv().unwrap();
                notify.push(2, vec![seq]);
                notify.push(1, vec![seq]);
            }
            send.recv().unwrap();
            notify.fail(NotificationFault::Disconnected);
            notify.fail(NotificationFault::Overflow);
        });
        let mut elapsed = Vec::new();
        for seq in 0..100u8 {
            let start = Instant::now();
            trigger.send(()).unwrap();
            let mut received = [0; 2];
            while received != [1, 1] {
                inbox.wait().unwrap();
                while let Some((kind, _, bytes)) = inbox.receive().unwrap() {
                    assert_eq!(bytes, [seq]);
                    received[(kind - 1) as usize] += 1;
                }
                assert!(start.elapsed() < Duration::from_secs(2));
            }
            elapsed.push(start.elapsed().as_micros());
        }
        trigger.send(()).unwrap();
        producer.join().unwrap();
        inbox.wait().unwrap();
        assert_eq!(inbox.receive().unwrap_err(), "ble_runtime_disconnected");
        elapsed.sort_unstable();
        eprintln!(
            "synthetic notify n=100 p50_us={} p95_us={}",
            elapsed[49], elapsed[94]
        );
    }
    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../../tests/fixtures/security1.json")).unwrap()
    }
    fn value(f: &serde_json::Value, k: &str, n: usize) -> Vec<u8> {
        unhex(f[k].as_str().unwrap(), n).unwrap()
    }
    #[test]
    fn official_security1_handshake_and_continuous_ctr_match_openssl() {
        let f = fixture();
        let mut request = 0;
        let mut cipher = negotiate(
            |data| {
                assert_eq!(number(data, 2).unwrap(), 1);
                let payload = bytes(data, 11).unwrap();
                let response = if request == 0 {
                    assert_eq!(
                        bytes(bytes(payload, 20).unwrap(), 1).unwrap(),
                        value(&f, "clientPublic", 32)
                    );
                    message(
                        1,
                        21,
                        &[
                            blob(2, &value(&f, "devicePublic", 32)),
                            blob(3, &value(&f, "iv", 16)),
                        ]
                        .concat(),
                    )
                } else {
                    assert_eq!(number(payload, 1).unwrap(), 2);
                    assert_eq!(
                        bytes(bytes(payload, 22).unwrap(), 2).unwrap(),
                        value(&f, "proof0", 32)
                    );
                    message(3, 23, &blob(3, &value(&f, "proof1", 32)))
                };
                request += 1;
                Ok([num(2, 1), blob(11, &response)].concat())
            },
            value(&f, "clientSecret", 32).try_into().unwrap(),
        )
        .unwrap();
        let mut continuation = b"synthetic STATUS request then response".to_vec();
        cipher.apply_keystream(&mut continuation);
        assert_eq!(continuation, value(&f, "continuation", continuation.len()));
        assert_eq!(request, 2);
    }
    #[test]
    fn rejects_low_order_peer_before_issuing_client_proof() {
        let result = negotiate(
            |_| {
                Ok([
                    num(2, 1),
                    blob(
                        11,
                        &message(1, 21, &[blob(2, &[0; 32]), blob(3, &[0; 16])].concat()),
                    ),
                ]
                .concat())
            },
            [1; 32],
        );
        assert!(matches!(result,Err(e) if e=="security_low_order_key"));
    }
}
