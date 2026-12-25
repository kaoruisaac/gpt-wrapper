use super::super::transport::RuntimeStep;
use btleplug::{
    api::{
        Central, CentralEvent, CentralState, CharPropFlags, Characteristic, Manager as _,
        Peripheral as _, ScanFilter, Service, WriteType,
    },
    platform::{Adapter, Manager, Peripheral, PeripheralId},
};
use futures_util::StreamExt;
use serde::Serialize;
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::OnceCell;
use uuid::Uuid;

const SERVICE: Uuid = Uuid::from_u128(0x021a9004_0382_4aea_bff4_6b3f1c5adfb4);
const DESCRIPTION: Uuid = Uuid::from_u128(0x00002901_0000_1000_8000_00805f9b34fb);
const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Apartment;
impl Apartment {
    pub fn enter() -> Result<Self, String> {
        runtime().map(|_| Self)
    }
}

fn runtime() -> Result<&'static Runtime, String> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .enable_time()
                .build()
                .map_err(|_| "ble_runtime_failed".into())
        })
        .as_ref()
        .map_err(Clone::clone)
}

async fn bounded<T>(
    operation: &'static str,
    task: impl Future<Output = btleplug::Result<T>>,
) -> Result<T, String> {
    tokio::time::timeout(IO_TIMEOUT, task)
        .await
        .map_err(|_| format!("ble_{operation}_timeout"))?
        .map_err(|_| format!("ble_{operation}_failed"))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    peripheral: Peripheral,
    #[serde(skip)]
    observation: Option<Observation>,
}

pub fn scan() -> Result<Vec<Target>, String> {
    let _guard = super::DISCOVERY.lock().map_err(|_| "ble_discovery_lock")?;
    scan_named(false, None, Duration::from_secs(5), &|| true)
}
pub fn runtime_scan(
    expected: Option<&str>,
    duration: Duration,
    active: &dyn Fn() -> bool,
) -> Result<Vec<Target>, String> {
    scan_named(true, expected, duration, active)
}
fn scan_named(
    runtime_mode: bool,
    expected: Option<&str>,
    duration: Duration,
    active: &dyn Fn() -> bool,
) -> Result<Vec<Target>, String> {
    runtime()?.block_on(async {
        let adapter = adapter().await?;
        if bounded("state", adapter.adapter_state()).await? != CentralState::PoweredOn {
            return Err("ble_unavailable_check_bluetooth_and_permissions".into());
        }
        if runtime_mode {
            return observed_runtime_scan(adapter, expected, duration, active).await;
        }
        // Keep CoreBluetooth peripheral identities used by live runtime links.
        bounded("scan_start", adapter.start_scan(ScanFilter::default())).await?;
        let until = std::time::Instant::now() + duration;
        while active() && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        bounded("scan_stop", adapter.stop_scan()).await?;
        let mut results = Vec::new();
        for peripheral in bounded("scan_results", adapter.peripherals()).await? {
            let Some(name) = bounded("properties", peripheral.properties())
                .await
                .ok()
                .flatten()
                .and_then(|props| props.local_name)
                .filter(|name| name.starts_with("PROV_GPT_"))
            else {
                continue;
            };
            results.push(Target {
                id: peripheral.id().to_string(),
                name,
                peripheral,
                observation: None,
            });
            if results.len() == 64 {
                break;
            }
        }
        results.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(results)
    })
}

async fn adapter() -> Result<&'static Adapter, String> {
    static ADAPTER: OnceCell<Adapter> = OnceCell::const_new();
    ADAPTER
        .get_or_try_init(|| async {
            let manager = bounded("manager", Manager::new()).await?;
            bounded("adapter", manager.adapters())
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| "ble_adapter_missing".to_owned())
        })
        .await
}

#[derive(Clone)]
struct Observation {
    epoch: Instant,
    name: Option<(Instant, String)>,
    services: Option<(Instant, Vec<Uuid>)>,
}

impl Observation {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            name: None,
            services: None,
        }
    }

    fn record(&mut self, at: Instant, name: Option<String>, services: Vec<Uuid>) {
        if at < self.epoch {
            return;
        }
        // The scan response can supply the name separately from the service UUID.
        if let Some(name) = name {
            self.name = Some((at, name));
        }
        if !services.is_empty() {
            self.services = Some((at, services));
        }
    }

    fn runtime(&self) -> Option<(&str, Instant)> {
        let (name_at, name) = self.name.as_ref()?;
        let (services_at, services) = self.services.as_ref()?;
        (name.starts_with("GPTW_BLE_") && services.contains(&RUNTIME_SERVICE))
            .then_some((name.as_str(), (*name_at).min(*services_at)))
    }
}

async fn observed_runtime_scan(
    adapter: &Adapter,
    expected: Option<&str>,
    duration: Duration,
    active: &dyn Fn() -> bool,
) -> Result<Vec<Target>, String> {
    let mut events = bounded("runtime_scan_events", adapter.events()).await?;
    if !active() {
        return Err("ble_runtime_scan_cancelled_or_deadline".into());
    }
    let started = runtime_bounded(
        "runtime_scan_start",
        adapter.start_observed_scan(ScanFilter::default()),
        active,
        &|| Ok(()),
    )
    .await;
    let collected = async {
        let epoch = started?;
        let until = epoch + duration;
        let mut seen = HashMap::<PeripheralId, Observation>::new();
        while active() && Instant::now() < until {
            let poll =
                Duration::from_millis(40).min(until.saturating_duration_since(Instant::now()));
            let Ok(event) = tokio::time::timeout(poll, events.next()).await else {
                continue;
            };
            match event.ok_or("ble_runtime_scan_stream_closed")? {
                CentralEvent::CoreBluetoothAdvertisement {
                    id,
                    at,
                    name,
                    services,
                } if (epoch..until).contains(&at) => {
                    let related = services.contains(&RUNTIME_SERVICE)
                        || services.contains(&SERVICE)
                        || name.as_ref().is_some_and(|name| {
                            name.starts_with("GPTW_BLE_") || name.starts_with("PROV_GPT_")
                        });
                    if seen.contains_key(&id) || (related && seen.len() < 64) {
                        let observation = seen
                            .entry(id.clone())
                            .or_insert_with(|| Observation::new(epoch));
                        observation.record(at, name, services);
                        // Never finish on the name alone, a cached identity or another
                        // peripheral's service. Still stop and revalidate after the loop.
                        if super::scan_complete(
                            expected,
                            observation.runtime().map(|(name, _)| name),
                        ) && adapter.peripheral(&id).await.is_ok()
                        {
                            break;
                        }
                    }
                }
                CentralEvent::DeviceDisconnected(id) => {
                    seen.remove(&id);
                }
                CentralEvent::StateUpdate(state) if state != CentralState::PoweredOn => {
                    return Err("ble_unavailable_check_bluetooth_and_permissions".into());
                }
                _ => {}
            }
        }
        Ok::<_, String>((epoch, seen))
    }
    .await;
    let stopped = bounded("runtime_scan_stop", adapter.stop_scan()).await;
    let (epoch, seen) = collected?;
    stopped?;
    if !active() {
        return Err("ble_runtime_scan_cancelled_or_deadline".into());
    }
    let mut targets = Vec::new();
    for (id, observation) in seen {
        if diagnostic()
            && observation.name.as_ref().is_some_and(|(_, name)| {
                name.starts_with("GPTW_BLE_") || name.starts_with("PROV_GPT_")
            })
        {
            let name = observation.name.as_ref().map(|(_, name)| name.as_str());
            let uuids = observation.services.as_ref().map(|(_, uuids)| uuids);
            eprintln!("[esp32-ble] mac_scan epoch={} elapsed_ms={} id={id} advertised_name={name:?} advertised_uuids={uuids:?} eligible={}", epoch_id(epoch), epoch.elapsed().as_millis(), observation.runtime().is_some());
        }
        let Some((name, _)) = observation.runtime() else {
            continue;
        };
        if let Ok(peripheral) = adapter.peripheral(&id).await {
            targets.push(Target {
                id: id.to_string(),
                name: name.to_owned(),
                peripheral,
                observation: Some(observation),
            });
        }
    }
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(targets)
}

fn epoch_id(at: Instant) -> u128 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    at.saturating_duration_since(*ORIGIN.get_or_init(|| at))
        .as_micros()
}

pub(super) fn diagnostic() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("GPTW_BLE_DIAGNOSTICS").is_some_and(|v| v == "1"))
}

pub(super) struct Transport {
    target: Target,
    endpoints: HashMap<String, btleplug::api::Characteristic>,
}

impl Transport {
    pub(super) fn connect(target: &Target) -> Result<Self, String> {
        let mut transport = Self {
            target: target.clone(),
            endpoints: HashMap::new(),
        };
        runtime()?.block_on(async {
            // CoreBluetooth handles link pairing when the peripheral requests it.
            // The application handshake runs in the common Security-1 layer.
            let peripheral = &transport.target.peripheral;
            bounded("connect", peripheral.connect()).await?;
            bounded("discover", peripheral.discover_services()).await?;
            let service = peripheral
                .services()
                .into_iter()
                .find(|service| service.uuid == SERVICE)
                .ok_or("E21_missing_service")?;
            for characteristic in service.characteristics {
                for descriptor in &characteristic.descriptors {
                    if descriptor.uuid == DESCRIPTION {
                        let value =
                            bounded("descriptor", peripheral.read_descriptor(descriptor)).await?;
                        if let Ok(name) = String::from_utf8(value) {
                            if transport
                                .endpoints
                                .insert(name, characteristic.clone())
                                .is_some()
                            {
                                return Err("E21_duplicate_endpoint".into());
                            }
                        }
                    }
                }
            }
            for endpoint in [
                "prov-session",
                "prov-scan",
                "prov-config",
                "prov-ctrl",
                "gptw-setup",
            ] {
                if !transport.endpoints.contains_key(endpoint) {
                    return Err("E21_missing_endpoint".into());
                }
            }
            Ok::<(), String>(())
        })?;
        Ok(transport)
    }

    pub(super) fn exchange(&self, endpoint: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        let characteristic = self.endpoints.get(endpoint).ok_or("ble_missing_endpoint")?;
        let peripheral = &self.target.peripheral;
        runtime()?
            .block_on(async {
                bounded(
                    "write",
                    peripheral.write(characteristic, data, WriteType::WithResponse),
                )
                .await?;
                bounded("read", peripheral.read(characteristic)).await
            })
            .map_err(|reason| format!("ble_endpoint_{endpoint}_{reason}"))
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Ok(runtime) = runtime() {
            let peripheral = self.target.peripheral.clone();
            let _ = runtime.block_on(bounded("disconnect", peripheral.disconnect()));
        }
    }
}

const RUNTIME_SERVICE: Uuid = Uuid::from_u128(0x9f7a1000_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_WRITE: Uuid = Uuid::from_u128(0x9f7a1001_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_CONTROL: Uuid = Uuid::from_u128(0x9f7a1002_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_AUDIO: Uuid = Uuid::from_u128(0x9f7a1003_6d36_4b9a_a3e0_38a02a72b901);
pub struct RuntimeLink {
    peripheral: Peripheral,
    write: Option<btleplug::api::Characteristic>,
    alive: Arc<AtomicBool>,
    generation: u64,
    began: Instant,
    owns_connection: bool,
    task: Option<tokio::task::JoinHandle<()>>,
    inbox: super::Inbox,
    status_at: std::cell::Cell<std::time::Instant>,
}
impl RuntimeLink {
    pub fn connect(
        target: &Target,
        active: &dyn Fn() -> bool,
        step: &dyn Fn(RuntimeStep),
        generation: u64,
        attempt: u32,
    ) -> Result<Self, String> {
        let (inbox, queue) = super::Inbox::new();
        let mut link = Self {
            peripheral: target.peripheral.clone(),
            write: None,
            alive: Arc::new(AtomicBool::new(true)),
            generation,
            began: Instant::now(),
            owns_connection: false,
            task: None,
            inbox,
            status_at: std::cell::Cell::new(std::time::Instant::now() - Duration::from_secs(1)),
        };
        let observation = target
            .observation
            .as_ref()
            .ok_or("ble_runtime_advertisement_missing")?;
        let (seen_name, seen_at) = observation
            .runtime()
            .ok_or("ble_runtime_advertisement_missing")?;
        if seen_name != target.name {
            return Err("ble_runtime_advertisement_identity_changed".into());
        }
        // A target can wait behind another serialized discovery, so check at point of use.
        if seen_at.elapsed() >= Duration::from_secs(8) || !active() {
            return Err("ble_runtime_advertisement_expired".into());
        }
        if diagnostic() {
            static OS: OnceLock<String> = OnceLock::new();
            let os = OS.get_or_init(|| {
                std::process::Command::new("/usr/bin/sw_vers")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_else(|| "unavailable".into())
            });
            eprintln!("[esp32-ble] mac_connect generation={generation} attempt={attempt} epoch={} id={} name={} scan_age_ms={} btleplug=0.13.5 app={} os={os}", epoch_id(observation.epoch), target.id, target.name, seen_at.elapsed().as_millis(), env!("CARGO_PKG_VERSION"));
        }
        runtime()?.block_on(async {
            link.check()?;
            if link.operation("runtime_connected", link.peripheral.is_connected(), active).await? {
                return Err("ble_runtime_connection_already_active".into());
            }
            link.owns_connection = true;
            link.operation("runtime_connect", link.peripheral.connect(), active).await?;
            step(RuntimeStep::DeviceOpen);
            let (write, control, audio) = discover_runtime_roles(
                |round| {
                    let link = &link;
                    async move {
                        link.operation("runtime_discover", link.peripheral.discover_fresh_services(), active).await?;
                    let services = link.peripheral.services();
                    if diagnostic() {
                        let discovered: Vec<_> = services.iter().map(|s| (s.uuid, s.characteristics.iter()
                            .map(|c| (c.uuid, c.properties)).collect::<Vec<_>>())).collect();
                        let outcome = runtime_roles(&services).map(|_| ());
                        eprintln!("[esp32-ble] mac_gatt generation={generation} round={round} elapsed_ms={} outcome={outcome:?} discovered={discovered:?}", link.began.elapsed().as_millis());
                    }
                        Ok(services)
                    }
                },
                active,
            ).await?;
            step(RuntimeStep::Service);
            step(RuntimeStep::Characteristics);
            let mut stream = link.operation("notifications", link.peripheral.notifications(), active).await?;
            let peripheral = link.peripheral.clone();
            let alive = link.alive.clone();
            link.task = Some(runtime()?.spawn(async move {
                while let Some(n) = stream.next().await {
                    if !alive.load(Ordering::Acquire) || peripheral.gatt_fault().is_some() {
                        break;
                    }
                    if n.service_uuid == RUNTIME_SERVICE && n.uuid == RUNTIME_CONTROL {
                        queue.push(1, n.value);
                    } else if n.service_uuid == RUNTIME_SERVICE && n.uuid == RUNTIME_AUDIO {
                        queue.push(2, n.value);
                    }
                }
                queue.fail(super::NotificationFault::Disconnected);
            }));
            for (c, label, milestone) in [
                (control, "runtime_control_subscribe", RuntimeStep::ControlSubscribed),
                (audio, "runtime_audio_subscribe", RuntimeStep::AudioSubscribed),
            ] {
                link.operation(label, link.peripheral.subscribe(&c), active).await?;
                step(milestone);
            }
            if !link.operation("runtime_connected", link.peripheral.is_connected(), active).await? {
                return Err("ble_runtime_device_disconnected".into());
            }
            link.write = Some(write);
            step(RuntimeStep::SessionActive);
            Ok::<(), String>(())
        })?;
        Ok(link)
    }
    fn check(&self) -> Result<(), String> {
        check_link(&self.peripheral, &self.alive)
    }

    async fn operation<T>(
        &self,
        label: &str,
        task: impl Future<Output = btleplug::Result<T>>,
        active: &dyn Fn() -> bool,
    ) -> Result<T, String> {
        let started = Instant::now();
        let result = runtime_bounded(label, task, active, &|| self.check()).await;
        if diagnostic() {
            eprintln!("[esp32-ble] mac_operation generation={} operation={label} elapsed_ms={} outcome={:?}", self.generation, started.elapsed().as_millis(), result.as_ref().map(|_| ()));
        }
        result
    }
    pub fn payload(&self) -> Result<usize, String> {
        self.check()?;
        // CoreBluetooth owns MTU/PHY negotiation; never force a hypothetical 247-byte MTU.
        Ok(self.peripheral.mtu().saturating_sub(3) as usize)
    }
    pub fn wait(&self) -> Result<(), String> {
        self.inbox.wait()
    }
    pub fn receive(&self) -> Result<Option<super::ReceivedFragment>, String> {
        self.check()?;
        if self.status_at.get().elapsed() >= Duration::from_millis(100) {
            self.status_at.set(std::time::Instant::now());
            let connected = runtime()?.block_on(async {
                tokio::time::timeout(Duration::from_millis(500), self.peripheral.is_connected())
                    .await
                    .map_err(|_| "ble_runtime_connected_timeout")?
                    .map_err(|_| "ble_runtime_connected_failed")
            })?;
            if !connected {
                return Err("ble_runtime_disconnected".into());
            }
        }
        let packet = self.inbox.receive()?;
        self.check()?;
        Ok(packet)
    }
    pub fn writer(&self) -> Result<RuntimeWriter, String> {
        self.check()?;
        Ok(RuntimeWriter {
            alive: self.alive.clone(),
            peripheral: self.peripheral.clone(),
            write: self.write.clone().ok_or("ble_write_missing")?,
        })
    }
}
impl Drop for RuntimeLink {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Ok(rt) = runtime() {
            let result = if self.owns_connection {
                // Disconnect removes the CCCDs with the link. Avoid queuing an
                // unsubscribe behind a timed-out subscribe or a retired handle.
                Some(rt.block_on(tokio_disconnect(&self.peripheral)))
            } else {
                None
            };
            if diagnostic() {
                eprintln!("[esp32-ble] mac_cleanup generation={} elapsed_ms={} fault={:?} disconnect={result:?}", self.generation, self.began.elapsed().as_millis(), self.peripheral.gatt_fault());
            }
        }
    }
}

async fn tokio_disconnect(peripheral: &Peripheral) -> Result<(), String> {
    tokio::time::timeout(Duration::from_millis(750), peripheral.disconnect())
        .await
        .map_err(|_| "ble_runtime_disconnect_timeout".to_owned())?
        .map_err(|error| error.to_string())
}

fn check_link(peripheral: &Peripheral, alive: &AtomicBool) -> Result<(), String> {
    if let Some((reason, _)) = peripheral.gatt_fault() {
        return Err(reason.into());
    }
    if !alive.load(Ordering::Acquire) {
        return Err("ble_runtime_link_retired".into());
    }
    Ok(())
}

async fn discover_runtime_roles<F>(
    mut discover: impl FnMut(u8) -> F,
    active: &dyn Fn() -> bool,
) -> Result<(Characteristic, Characteristic, Characteristic), String>
where
    F: Future<Output = Result<BTreeSet<Service>, String>>,
{
    let first = discover(1).await?;
    match runtime_roles(&first) {
        Ok(roles) => Ok(roles),
        Err(reason) if !active() => Err(reason.into()),
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !active() {
                return Err("ble_runtime_discover_cancelled_or_deadline".into());
            }
            runtime_roles(&discover(2).await?).map_err(str::to_owned)
        }
    }
}

fn runtime_roles(
    services: &BTreeSet<Service>,
) -> Result<(Characteristic, Characteristic, Characteristic), &'static str> {
    let mut matches = services.iter().filter(|s| s.uuid == RUNTIME_SERVICE);
    let Some(service) = matches.next() else {
        return Err(
            if services.iter().all(|s| {
                matches!(
                    s.uuid.as_u128(),
                    0x00001800_0000_1000_8000_00805f9b34fb | 0x00001801_0000_1000_8000_00805f9b34fb
                )
            }) {
                "ble_runtime_gatt_empty_or_generic_only"
            } else if services.iter().any(|s| s.uuid == SERVICE) {
                "ble_runtime_gatt_setup_only"
            } else {
                "ble_runtime_service_missing"
            },
        );
    };
    if !service.primary || matches.next().is_some() {
        return Err("ble_runtime_service_incomplete");
    }
    let role = |uuid, flags| {
        let mut matches = service.characteristics.iter().filter(|c| c.uuid == uuid);
        let first = matches.next()?;
        (matches.next().is_none() && first.properties.contains(flags)).then(|| first.clone())
    };
    match (
        role(RUNTIME_WRITE, CharPropFlags::WRITE),
        role(RUNTIME_CONTROL, CharPropFlags::NOTIFY),
        role(RUNTIME_AUDIO, CharPropFlags::NOTIFY),
    ) {
        (Some(write), Some(control), Some(audio)) => Ok((write, control, audio)),
        _ => Err("ble_runtime_service_incomplete"),
    }
}

pub struct RuntimeWriter {
    alive: Arc<AtomicBool>,
    peripheral: Peripheral,
    write: btleplug::api::Characteristic,
}
impl RuntimeWriter {
    pub fn payload(&self) -> Result<usize, String> {
        check_link(&self.peripheral, &self.alive)?;
        Ok(self.peripheral.mtu().saturating_sub(3) as usize)
    }
    pub fn write(&self, p: &[u8], timeout: Duration) -> Result<(), String> {
        check_link(&self.peripheral, &self.alive)?;
        runtime()?.block_on(async {
            tokio::time::timeout(
                timeout,
                self.peripheral
                    .write(&self.write, p, WriteType::WithResponse),
            )
            .await
            .map_err(|_| "ble_runtime_write_timeout".to_owned())?
            .map_err(|error| format!("ble_runtime_write_failed: {error}"))?;
            check_link(&self.peripheral, &self.alive)
        })
    }
}

async fn runtime_bounded<T>(
    label: &str,
    task: impl Future<Output = btleplug::Result<T>>,
    active: &dyn Fn() -> bool,
    check: &dyn Fn() -> Result<(), String>,
) -> Result<T, String> {
    let began = std::time::Instant::now();
    let mut task = Box::pin(task);
    loop {
        check()?;
        if !active() {
            return Err(format!("ble_{label}_cancelled_or_deadline"));
        }
        match tokio::time::timeout(Duration::from_millis(100), task.as_mut()).await {
            Ok(result) => {
                check()?;
                if !active() {
                    return Err(format!("ble_{label}_cancelled_or_deadline"));
                }
                return result.map_err(|error| {
                    if diagnostic() {
                        eprintln!("[esp32-ble] mac_callback_error operation={label} error={error}");
                    }
                    format!("ble_{label}_failed")
                });
            }
            Err(_) if began.elapsed() >= IO_TIMEOUT => return Err(format!("ble_{label}_timeout")),
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_scan_requires_fresh_name_and_runtime_service() {
        let epoch = Instant::now();
        let before = epoch - Duration::from_millis(1);
        let mut previous = Observation::new(before);
        previous.record(
            before,
            Some("GPTW_BLE_123456".into()),
            vec![RUNTIME_SERVICE],
        );
        assert!(previous.runtime().is_some());

        let mut current = Observation::new(epoch);
        // Even a callback forwarded during the new scan can have an old native timestamp.
        current.record(
            before,
            Some("GPTW_BLE_123456".into()),
            vec![RUNTIME_SERVICE],
        );
        current.record(epoch, Some("GPTW_BLE_123456".into()), vec![]);
        assert!(current.runtime().is_none());
        let wanted = Some("GPTW_BLE_123456");
        let complete = |obs: &Observation| {
            super::super::scan_complete(wanted, obs.runtime().map(|(name, _)| name))
        };
        assert!(!complete(&current));
        let mut other = Observation::new(epoch);
        other.record(epoch, None, vec![RUNTIME_SERVICE]);
        assert!(!complete(&other));
        other.record(epoch, Some("GPTW_BLE_654321".into()), vec![]);
        assert!(!complete(&other));
        current.record(epoch, None, vec![SERVICE]);
        assert!(current.runtime().is_none());
        current.record(epoch, None, vec![RUNTIME_SERVICE]);
        assert_eq!(current.runtime(), Some(("GPTW_BLE_123456", epoch)));
        assert!(complete(&current));
        current.record(epoch, Some("PROV_GPT_123456".into()), vec![SERVICE]);
        assert!(current.runtime().is_none());
    }

    fn service(uuid: Uuid, roles: &[(Uuid, CharPropFlags)]) -> Service {
        Service {
            uuid,
            primary: true,
            characteristics: roles
                .iter()
                .map(|&(id, properties)| Characteristic {
                    uuid: id,
                    service_uuid: uuid,
                    properties,
                    descriptors: BTreeSet::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn actual_gatt_classifies_missing_and_requires_all_roles() {
        let setup = service(SERVICE, &[]);
        assert_eq!(
            runtime_roles(&BTreeSet::new()).unwrap_err(),
            "ble_runtime_gatt_empty_or_generic_only"
        );
        assert_eq!(
            runtime_roles(&BTreeSet::from([setup])).unwrap_err(),
            "ble_runtime_gatt_setup_only"
        );
        let mut roles = [
            (RUNTIME_WRITE, CharPropFlags::WRITE_WITHOUT_RESPONSE),
            (RUNTIME_CONTROL, CharPropFlags::NOTIFY),
            (RUNTIME_AUDIO, CharPropFlags::NOTIFY),
        ];
        let discovered = || service(RUNTIME_SERVICE, &[]);
        assert_eq!(
            runtime_roles(&BTreeSet::from([discovered()])).unwrap_err(),
            "ble_runtime_service_incomplete"
        );
        assert_eq!(
            runtime_roles(&BTreeSet::from([service(RUNTIME_SERVICE, &roles)])).unwrap_err(),
            "ble_runtime_service_incomplete"
        );
        roles[0].1 = CharPropFlags::WRITE;
        assert!(runtime_roles(&BTreeSet::from([service(RUNTIME_SERVICE, &roles)])).is_ok());
    }

    #[test]
    fn only_completed_gatt_with_missing_roles_can_rediscover_on_the_same_link() {
        runtime().unwrap().block_on(async {
            let roles = [
                (RUNTIME_WRITE, CharPropFlags::WRITE),
                (RUNTIME_CONTROL, CharPropFlags::NOTIFY),
                (RUNTIME_AUDIO, CharPropFlags::NOTIFY),
            ];
            let mut rounds = Vec::new();
            let result = discover_runtime_roles(
                |round| {
                    rounds.push(round);
                    let services = if round == 1 {
                        BTreeSet::new()
                    } else {
                        BTreeSet::from([service(RUNTIME_SERVICE, &roles)])
                    };
                    std::future::ready(Ok(services))
                },
                &|| true,
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(rounds, [1, 2]);

            rounds.clear();
            let result = discover_runtime_roles(
                |round| {
                    rounds.push(round);
                    std::future::ready(Err("ble_runtime_services_invalidated".into()))
                },
                &|| true,
            )
            .await;
            assert_eq!(result.unwrap_err(), "ble_runtime_services_invalidated");
            assert_eq!(rounds, [1]);

            rounds.clear();
            let result = discover_runtime_roles(
                |round| {
                    rounds.push(round);
                    std::future::ready(Ok(BTreeSet::new()))
                },
                &|| false,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(rounds, [1]);
        });
    }

    #[test]
    fn bounded_operation_discards_cancelled_and_invalidated_results() {
        runtime().unwrap().block_on(async {
            let active = AtomicBool::new(true);
            let result = runtime_bounded(
                "test",
                async {
                    active.store(false, Ordering::Release);
                    Ok(1)
                },
                &|| active.load(Ordering::Acquire),
                &|| Ok(()),
            )
            .await;
            assert_eq!(result, Err("ble_test_cancelled_or_deadline".into()));
            let fresh = AtomicBool::new(true);
            let result = runtime_bounded(
                "test",
                async {
                    fresh.store(false, Ordering::Release);
                    Ok(1)
                },
                &|| true,
                &|| {
                    fresh
                        .load(Ordering::Acquire)
                        .then_some(())
                        .ok_or("ble_runtime_services_invalidated".into())
                },
            )
            .await;
            assert_eq!(result, Err("ble_runtime_services_invalidated".into()));
        });
    }
}
