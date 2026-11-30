use btleplug::{
    api::{Central, CentralState, Manager as _, Peripheral as _, ScanFilter, WriteType},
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
        bounded("clear_scan", adapter.clear_peripherals()).await?;
        bounded("scan_start", adapter.start_scan(ScanFilter::default())).await?;
        tokio::time::sleep(Duration::from_secs(5)).await;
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
            runtime.spawn(async move {
                let _ = bounded("disconnect", peripheral.disconnect()).await;
            });
        }
    }
}
