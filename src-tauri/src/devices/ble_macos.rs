use super::super::transport::RuntimeStep;
use btleplug::{
    api::{
        Central, CentralState, CharPropFlags, Manager as _, Peripheral as _, ScanFilter, WriteType,
    },
    platform::{Adapter, Manager, Peripheral},
};
use serde::Serialize;
use std::{collections::HashMap, future::Future, sync::OnceLock, time::Duration};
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
}

pub fn scan() -> Result<Vec<Target>, String> {
    let _guard = super::DISCOVERY.lock().map_err(|_| "ble_discovery_lock")?;
    scan_named(false, Duration::from_secs(5), &|| true)
}
pub fn runtime_scan(duration: Duration, active: &dyn Fn() -> bool) -> Result<Vec<Target>, String> {
    scan_named(true, duration, active)
}
fn scan_named(
    runtime_mode: bool,
    duration: Duration,
    active: &dyn Fn() -> bool,
) -> Result<Vec<Target>, String> {
    runtime()?.block_on(async {
        static ADAPTER: OnceCell<Adapter> = OnceCell::const_new();
        let adapter = ADAPTER
            .get_or_try_init(|| async {
                let manager = bounded("manager", Manager::new()).await?;
                bounded("adapter", manager.adapters())
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| "ble_adapter_missing".to_owned())
            })
            .await?;
        if bounded("state", adapter.adapter_state()).await? != CentralState::PoweredOn {
            return Err("ble_unavailable_check_bluetooth_and_permissions".into());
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
                .filter(|props| !runtime_mode || props.services.contains(&RUNTIME_SERVICE))
                .and_then(|props| props.local_name)
                .filter(|name| {
                    name.starts_with(if runtime_mode {
                        "GPTW_BLE_"
                    } else {
                        "PROV_GPT_"
                    })
                })
            else {
                continue;
            };
            results.push(Target {
                id: peripheral.id().to_string(),
                name,
                peripheral,
            });
            if results.len() == 64 {
                break;
            }
        }
        results.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(results)
    })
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
    subscriptions: Vec<btleplug::api::Characteristic>,
    task: Option<tokio::task::JoinHandle<()>>,
    inbox: super::Inbox,
    status_at: std::cell::Cell<std::time::Instant>,
}
impl RuntimeLink {
    pub fn connect(
        target: &Target,
        active: &dyn Fn() -> bool,
        step: &dyn Fn(RuntimeStep),
    ) -> Result<Self, String> {
        use futures_util::StreamExt;
        let (inbox, queue) = super::Inbox::new();
        let mut link = Self {
            peripheral: target.peripheral.clone(),
            write: None,
            subscriptions: Vec::new(),
            task: None,
            inbox,
            status_at: std::cell::Cell::new(std::time::Instant::now() - Duration::from_secs(1)),
        };
        runtime()?.block_on(async {
            runtime_bounded("runtime_connect", link.peripheral.connect(), active).await?;
            runtime_bounded(
                "runtime_discover",
                link.peripheral.discover_services(),
                active,
            )
            .await?;
            let service = link
                .peripheral
                .services()
                .into_iter()
                .find(|s| s.uuid == RUNTIME_SERVICE)
                .ok_or("ble_runtime_service_missing")?;
            step(RuntimeStep::Service);
            let mut stream =
                runtime_bounded("notifications", link.peripheral.notifications(), active).await?;
            link.task = Some(runtime()?.spawn(async move {
                while let Some(n) = stream.next().await {
                    if n.uuid == RUNTIME_CONTROL {
                        queue.push(1, n.value);
                    } else if n.uuid == RUNTIME_AUDIO {
                        queue.push(2, n.value);
                    }
                }
                queue.fail(super::NotificationFault::Disconnected);
            }));
            let mut control = None;
            let mut audio = None;
            for c in service.characteristics {
                if c.uuid == RUNTIME_WRITE && c.properties.contains(CharPropFlags::WRITE) {
                    link.write = Some(c);
                } else if c.uuid == RUNTIME_CONTROL && c.properties.contains(CharPropFlags::NOTIFY)
                {
                    control = Some(c);
                } else if c.uuid == RUNTIME_AUDIO && c.properties.contains(CharPropFlags::NOTIFY) {
                    audio = Some(c);
                }
            }
            let (Some(control), Some(audio)) = (control, audio) else {
                return Err("ble_runtime_service_incomplete".into());
            };
            if link.write.is_none() {
                return Err("ble_runtime_service_incomplete".into());
            }
            step(RuntimeStep::Characteristics);
            for (c, label, milestone) in [
                (
                    control,
                    "runtime_control_subscribe",
                    RuntimeStep::ControlSubscribed,
                ),
                (
                    audio,
                    "runtime_audio_subscribe",
                    RuntimeStep::AudioSubscribed,
                ),
            ] {
                runtime_bounded(label, link.peripheral.subscribe(&c), active).await?;
                link.subscriptions.push(c);
                step(milestone);
            }
            if !runtime_bounded("runtime_connected", link.peripheral.is_connected(), active).await?
            {
                return Err("ble_runtime_device_disconnected".into());
            }
            step(RuntimeStep::SessionActive);
            Ok::<(), String>(())
        })?;
        Ok(link)
    }
    pub fn payload(&self) -> Result<usize, String> {
        // CoreBluetooth owns MTU/PHY negotiation; never force a hypothetical 247-byte MTU.
        Ok(self.peripheral.mtu().saturating_sub(3) as usize)
    }
    pub fn receive(&self) -> Result<Option<super::ReceivedFragment>, String> {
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
        self.inbox.receive()
    }
    pub fn writer(&self) -> Result<RuntimeWriter, String> {
        Ok(RuntimeWriter {
            peripheral: self.peripheral.clone(),
            write: self.write.clone().ok_or("ble_write_missing")?,
        })
    }
}
impl Drop for RuntimeLink {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Ok(rt) = runtime() {
            let p = self.peripheral.clone();
            let subscriptions = std::mem::take(&mut self.subscriptions);
            rt.block_on(async move {
                for c in subscriptions {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(500), p.unsubscribe(&c)).await;
                }
                let _ = tokio::time::timeout(Duration::from_millis(750), p.disconnect()).await;
            });
        }
    }
}

pub struct RuntimeWriter {
    peripheral: Peripheral,
    write: btleplug::api::Characteristic,
}
impl RuntimeWriter {
    pub fn payload(&self) -> Result<usize, String> {
        Ok(self.peripheral.mtu().saturating_sub(3) as usize)
    }
    pub fn write(&self, p: &[u8], timeout: Duration) -> Result<(), String> {
        runtime()?.block_on(async {
            tokio::time::timeout(
                timeout,
                self.peripheral
                    .write(&self.write, p, WriteType::WithResponse),
            )
            .await
            .map_err(|_| "ble_runtime_write_timeout".to_owned())?
            .map_err(|error| format!("ble_runtime_write_failed: {error}"))
        })
    }
}

async fn runtime_bounded<T>(
    label: &str,
    task: impl Future<Output = btleplug::Result<T>>,
    active: &dyn Fn() -> bool,
) -> Result<T, String> {
    let began = std::time::Instant::now();
    let mut task = Box::pin(task);
    loop {
        if !active() {
            return Err(format!("ble_{label}_cancelled_or_deadline"));
        }
        match tokio::time::timeout(Duration::from_millis(100), task.as_mut()).await {
            Ok(result) => return result.map_err(|_| format!("ble_{label}_failed")),
            Err(_) if began.elapsed() >= IO_TIMEOUT => return Err(format!("ble_{label}_timeout")),
            Err(_) => {}
        }
    }
}
