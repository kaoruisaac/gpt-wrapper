use super::super::transport::RuntimeStep;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::GUID,
    Devices::Bluetooth::{
        Advertisement::{
            BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
        },
        BluetoothAddressType, BluetoothCacheMode, BluetoothLEDevice,
        GenericAttributeProfile::{
            GattCharacteristic, GattCommunicationStatus, GattDeviceService, GattSession,
            GattSessionStatus,
        },
    },
    Devices::Enumeration::{
        DeviceInformation, DeviceInformationCustomPairing, DevicePairingKinds,
        DevicePairingProtectionLevel, DevicePairingRequestedEventArgs, DevicePairingResultStatus,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
};
const SERVICE: GUID = GUID::from_u128(0x021a9004_0382_4aea_bff4_6b3f1c5adfb4);
const DESCRIPTION: GUID = GUID::from_u128(0x00002901_0000_1000_8000_00805f9b34fb);
pub struct Apartment;
impl Apartment {
    pub fn enter() -> Result<Self, String> {
        unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
            )
        }
        .map_err(|_| "winrt_initialization_failed".to_string())?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::WinRT::RoUninitialize();
        }
    }
}
fn win<T>(r: windows::core::Result<T>) -> Result<T, String> {
    win_at("operation", r)
}
fn win_at<T>(operation: &str, r: windows::core::Result<T>) -> Result<T, String> {
    // Only stable operation labels and HRESULTs reach Settings. Never include
    // WinRT messages, packet payloads, credentials or key material.
    r.map_err(|e| format!("ble_{operation}_failed_hresult_{:08X}", e.code().0 as u32))
}
fn pair_win<T>(r: windows::core::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("ble_pair_failed_hresult_{:08X}", e.code().0 as u32))
}
fn pair(device: &BluetoothLEDevice) -> Result<(), String> {
    // Refresh pairing state, while retaining the selected transport identity.
    let id = pair_win(device.DeviceId())?;
    let info = pair_win(pair_win(DeviceInformation::CreateFromIdAsync(&id))?.join())?;
    let pairing = pair_win(info.Pairing())?;
    if pair_win(pairing.IsPaired())? {
        return Ok(());
    }
    if !pair_win(pairing.CanPair())? {
        return Err("ble_pair_failed_cannot_pair".into());
    }
    let custom = pair_win(pairing.Custom())?;
    let token = pair_win(custom.PairingRequested(&TypedEventHandler::<
        DeviceInformationCustomPairing,
        DevicePairingRequestedEventArgs,
    >::new(|_, args| {
        if let Some(args) = args.as_ref() {
            if args.PairingKind()? == DevicePairingKinds::ConfirmOnly {
                args.Accept()?;
            }
        }
        Ok(())
    })))?;
    // Match the validated Bleak WinRT flow. Only an unsupported protection
    // level allows another OS pairing attempt; never bypass failed pairing.
    let outcome = (|| {
        for level in [
            DevicePairingProtectionLevel::EncryptionAndAuthentication,
            DevicePairingProtectionLevel::Encryption,
            DevicePairingProtectionLevel::Default,
        ] {
            let operation = if level == DevicePairingProtectionLevel::Default {
                custom.PairAsync(DevicePairingKinds::ConfirmOnly)
            } else {
                custom.PairWithProtectionLevelAsync(DevicePairingKinds::ConfirmOnly, level)
            };
            let result = pair_win(pair_win(operation)?.join())?;
            let status = pair_win(result.Status())?;
            if matches!(
                status,
                DevicePairingResultStatus::Paired | DevicePairingResultStatus::AlreadyPaired
            ) {
                return Ok(());
            }
            if status != DevicePairingResultStatus::ProtectionLevelCouldNotBeMet
                || level == DevicePairingProtectionLevel::Default
            {
                return Err(format!(
                    "ble_pair_failed_status_{}_level_{}",
                    status.0, level.0
                ));
            }
        }
        unreachable!("default pairing always returns an outcome");
    })();
    let cleanup = pair_win(custom.RemovePairingRequested(token));
    outcome?;
    cleanup
}
fn read(b: &windows::Storage::Streams::IBuffer) -> Result<Vec<u8>, String> {
    let mut out = vec![0; win(b.Length())? as usize];
    win(win(DataReader::FromBuffer(b))?.ReadBytes(&mut out))?;
    Ok(out)
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub name: String,
    pub address: u64,
    #[serde(skip)]
    address_type: BluetoothAddressType,
    #[serde(skip)]
    observed: Option<(Instant, Vec<GUID>)>,
}

fn diagnostic() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("GPTW_BLE_DIAGNOSTICS").is_some_and(|v| v == "1"))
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
    #[derive(Default)]
    struct Report {
        name: Option<String>,
        runtime_uuid: bool,
        observed: Option<(Instant, Vec<GUID>)>,
    }
    let diagnostic = runtime_mode && diagnostic();
    let found = Arc::new(Mutex::new(HashMap::<(u64, i32), Report>::new()));
    let shared = found.clone();
    let w = win_at("scan_create", BluetoothLEAdvertisementWatcher::new())?;
    win_at(
        "scan_active",
        w.SetScanningMode(
            windows::Devices::Bluetooth::Advertisement::BluetoothLEScanningMode::Active,
        ),
    )?;
    let token = win_at(
        "scan_received",
        w.Received(&TypedEventHandler::<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementReceivedEventArgs,
        >::new(move |_, args| {
            if let Some(a) = args.as_ref() {
                let adv = a.Advertisement()?;
                let name = adv.LocalName()?.to_string();
                let match_name = name.starts_with(if runtime_mode {
                    "GPTW_BLE_"
                } else {
                    "PROV_GPT_"
                });
                let mut advertised = Vec::new();
                let has_uuid = if !runtime_mode {
                    false
                } else if diagnostic {
                    advertised.extend(adv.ServiceUuids()?);
                    advertised.contains(&RUNTIME_SERVICE)
                } else {
                    adv.ServiceUuids()?
                        .into_iter()
                        .any(|uuid| uuid == RUNTIME_SERVICE)
                };
                if match_name || has_uuid {
                    let address = a.BluetoothAddress()?;
                    let address_type = a
                        .BluetoothAddressType()
                        .unwrap_or(BluetoothAddressType::Unspecified);
                    if let Ok(mut f) = shared.lock() {
                        let key = (address, address_type.0);
                        if f.contains_key(&key) || f.len() < 64 {
                            let report = f.entry(key).or_default();
                            if match_name {
                                report.name = Some(name);
                            }
                            report.runtime_uuid |= has_uuid;
                            if diagnostic && has_uuid {
                                report.observed = Some((Instant::now(), advertised));
                            }
                        }
                    }
                }
            }
            Ok(())
        })),
    )?;
    let start = win_at("scan_start", w.Start());
    if start.is_ok() {
        let began = std::time::Instant::now();
        while active() && began.elapsed() < duration {
            // Inspect the same per-address/type report used below. Always stop
            // outside the callback and without holding the reports lock.
            if expected.is_some()
                && found.lock().is_ok_and(|reports| {
                    reports.values().any(|report| {
                        report.runtime_uuid
                            && super::scan_complete(expected, report.name.as_deref())
                    })
                })
            {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
    let result = win_at("scan_stop", w.Stop());
    let _ = w.RemoveReceived(token);
    start?;
    result?;
    let mut out: Vec<_> = found
        .lock()
        .map_err(|_| "ble_scan_lock")?
        .iter()
        .filter_map(|(&(address, address_type), report)| {
            if runtime_mode && !report.runtime_uuid {
                return None;
            }
            Some(Target {
                id: format!("{address:012X}"),
                name: report.name.clone()?,
                address,
                address_type: BluetoothAddressType(address_type),
                observed: report.observed.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then(a.address_type.0.cmp(&b.address_type.0))
    });
    Ok(out)
}
fn gatt_failure(operation: &str, status: GattCommunicationStatus, protocol: Option<u8>) -> String {
    let code = format!("ble_{operation}_failed_status_{}", status.0);
    match protocol {
        Some(att) => format!("{code}_att_{att:02X}"),
        None => code,
    }
}
fn retry_discovery(reason: &str) -> bool {
    reason == "ble_session_inactive"
        || reason
            == format!(
                "ble_service_failed_status_{}",
                GattCommunicationStatus::Unreachable.0
            )
        || (reason.starts_with("ble_get_services_failed_hresult_") && reason.ends_with("80070016"))
}
fn discover_with_retry<T>(
    mut discover: impl FnMut() -> Result<T, String>,
    mut backoff: impl FnMut(),
) -> Result<T, String> {
    match discover() {
        Ok(link) => Ok(link),
        Err(reason) if retry_discovery(&reason) => {
            backoff();
            discover().map_err(|reason| format!("{reason}_attempt_2"))
        }
        Err(reason) => Err(reason),
    }
}
pub(super) struct Transport {
    device: BluetoothLEDevice,
    session: Option<GattSession>,
    services: Vec<GattDeviceService>,
    endpoints: HashMap<String, GattCharacteristic>,
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.endpoints.clear();
        for s in &self.services {
            let _ = s.Close();
        }
        if let Some(session) = &self.session {
            let _ = session.SetMaintainConnection(false);
            let _ = session.Close();
        }
        let _ = self.device.Close();
    }
}
impl Transport {
    pub fn connect(target: &Target) -> Result<Self, String> {
        discover_with_retry(
            || Self::discover(target),
            || thread::sleep(Duration::from_secs(1)),
        )
    }
    fn discover(target: &Target) -> Result<Self, String> {
        let device = win_at(
            "open_device",
            win_at(
                "open_device",
                BluetoothLEDevice::FromBluetoothAddressAsync(target.address),
            )?
            .join(),
        )?;
        // Own every handle immediately, including on discovery/pairing failure.
        let mut link = Self {
            device,
            session: None,
            services: Vec::new(),
            endpoints: HashMap::new(),
        };
        let device_id = win_at("session_device_id", link.device.BluetoothDeviceId())?;
        link.session = Some(win_at(
            "create_session",
            win_at("create_session", GattSession::FromDeviceIdAsync(&device_id))?.join(),
        )?);
        let session = link.session.as_ref().unwrap();
        if !win_at("session_can_maintain", session.CanMaintainConnection())? {
            return Err("ble_session_cannot_maintain".into());
        }
        win_at("session_maintain", session.SetMaintainConnection(true))?;
        let result = win_at(
            "get_services",
            win_at(
                "get_services",
                link.device
                    .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached),
            )?
            .join(),
        )?;
        let status = win_at("services_status", result.Status())?;
        if status != GattCommunicationStatus::Success {
            return Err(format!("ble_service_failed_status_{}", status.0));
        }
        // Uncached discovery initiates the connection; waiting before it can
        // deadlock on devices which only connect after a GATT request.
        for service in win_at("services_collection", result.Services())? {
            link.services.push(service);
        }
        let active_until = std::time::Instant::now() + Duration::from_secs(5);
        while win_at("session_status", session.SessionStatus())? != GattSessionStatus::Active {
            if std::time::Instant::now() >= active_until {
                return Err("ble_session_inactive".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        // The prototype connects/discovers first, then performs OS pairing.
        pair(&link.device)?;
        for service in &link.services {
            if win_at("service_uuid", service.Uuid())? != SERVICE {
                continue;
            }
            let chars = win_at(
                "get_characteristics",
                win_at(
                    "get_characteristics",
                    service.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached),
                )?
                .join(),
            )?;
            if win_at("characteristics_status", chars.Status())? != GattCommunicationStatus::Success
            {
                return Err("ble_characteristics_failed".into());
            }
            for ch in win_at("characteristics_collection", chars.Characteristics())? {
                let ds = win_at(
                    "get_descriptors",
                    win_at(
                        "get_descriptors",
                        ch.GetDescriptorsForUuidWithCacheModeAsync(
                            DESCRIPTION,
                            BluetoothCacheMode::Uncached,
                        ),
                    )?
                    .join(),
                )?;
                if win_at("descriptors_status", ds.Status())? != GattCommunicationStatus::Success {
                    continue;
                }
                for d in win_at("descriptors_collection", ds.Descriptors())? {
                    let r = win_at(
                        "read_descriptor",
                        win_at(
                            "read_descriptor",
                            d.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached),
                        )?
                        .join(),
                    )?;
                    if win_at("descriptor_status", r.Status())? != GattCommunicationStatus::Success
                    {
                        continue;
                    }
                    if let Ok(name) =
                        String::from_utf8(read(&win_at("descriptor_value", r.Value())?)?)
                    {
                        link.endpoints.insert(name, ch.clone());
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
            if !link.endpoints.contains_key(endpoint) {
                return Err("E21_missing_endpoint".into());
            }
        }
        Ok(link)
    }
    pub(super) fn exchange(&self, ep: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        self.exchange_inner(ep, data)
            .map_err(|reason| format!("ble_endpoint_{ep}_{reason}"))
    }
    fn exchange_inner(&self, ep: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        let ch = self.endpoints.get(ep).ok_or("ble_missing_endpoint")?;
        let writer = win(DataWriter::new())?;
        win(writer.WriteBytes(data))?;
        let result = win_at(
            "write_characteristic",
            win_at(
                "write_characteristic",
                ch.WriteValueWithResultAsync(&win(writer.DetachBuffer())?),
            )?
            .join(),
        )?;
        let status = win_at("write_status", result.Status())?;
        if status != GattCommunicationStatus::Success {
            let protocol = result
                .ProtocolError()
                .ok()
                .and_then(|value| value.Value().ok());
            return Err(gatt_failure("write", status, protocol));
        }
        let r = win_at(
            "read_characteristic",
            win_at(
                "read_characteristic",
                ch.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached),
            )?
            .join(),
        )?;
        let status = win_at("read_status", r.Status())?;
        if status != GattCommunicationStatus::Success {
            let protocol = r.ProtocolError().ok().and_then(|value| value.Value().ok());
            return Err(gatt_failure("read", status, protocol));
        }
        read(&win_at("characteristic_value", r.Value())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runtime_service_selection_accepts_only_one_exact_uuid_in_any_order() {
        let gap = GUID::from_u128(0x00001800_0000_1000_8000_00805f9b34fb);
        let gatt = GUID::from_u128(0x00001801_0000_1000_8000_00805f9b34fb);
        for uuids in [
            vec![RUNTIME_SERVICE],
            vec![RUNTIME_SERVICE, gap, gatt],
            vec![gap, RUNTIME_SERVICE, gatt],
            vec![gatt, gap, RUNTIME_SERVICE],
        ] {
            let expected = uuids
                .iter()
                .position(|uuid| *uuid == RUNTIME_SERVICE)
                .unwrap();
            let mut count = 0;
            assert_eq!(
                select_runtime_service(uuids.into_iter().map(Ok), &mut count),
                Ok(expected)
            );
            assert_eq!(count, 1);
        }
        for (uuids, expected_count) in [
            (vec![], 0),
            (vec![gap, gatt, RUNTIME_WRITE], 0),
            (vec![RUNTIME_SERVICE, gap, RUNTIME_SERVICE], 2),
        ] {
            let mut count = 0;
            assert_eq!(
                select_runtime_service(uuids.into_iter().map(Ok), &mut count).unwrap_err(),
                "ble_runtime_service_missing_or_ambiguous"
            );
            assert_eq!(count, expected_count);
        }
    }

    #[test]
    fn runtime_service_selection_preserves_uuid_read_errors() {
        let failure = win_at::<GUID>(
            "runtime_service_uuid",
            Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x80070005u32 as i32,
            ))),
        );
        for prefix in [
            vec![],
            vec![Ok(RUNTIME_SERVICE)],
            vec![Ok(RUNTIME_SERVICE), Ok(RUNTIME_SERVICE)],
        ] {
            let mut count = 0;
            assert_eq!(
                select_runtime_service(prefix.into_iter().chain([failure.clone()]), &mut count)
                    .unwrap_err(),
                "ble_runtime_service_uuid_failed_hresult_80070005"
            );
        }
    }

    #[test]
    fn discovery_retry_is_bounded_and_never_replays_security_failures() {
        let mut attempts = 0;
        let mut waits = 0;
        let failure = discover_with_retry::<()>(
            || {
                attempts += 1;
                Err("ble_get_services_failed_hresult_80070016".into())
            },
            || {
                waits += 1;
            },
        )
        .unwrap_err();
        assert_eq!((attempts, waits), (2, 1));
        assert!(failure.ends_with("_attempt_2"));
        for reason in [
            "ble_pair_failed_status_9_level_3",
            "security_device_proof",
            "E21_missing_endpoint",
            "ble_endpoint_prov-session_ble_read_failed",
        ] {
            let mut attempts = 0;
            let outcome = discover_with_retry::<()>(
                || {
                    attempts += 1;
                    Err(reason.into())
                },
                || panic!("non-discovery failures must not be retried"),
            );
            assert_eq!(attempts, 1);
            assert_eq!(outcome.unwrap_err(), reason);
        }
    }
    #[test]
    fn diagnostics_keep_hresult_and_operation_without_native_message() {
        let native = windows::core::Error::new(
            windows::core::HRESULT(0x80070005u32 as i32),
            "synthetic sensitive native message",
        );
        let failure = win_at::<()>("get_services", Err(native)).unwrap_err();
        assert_eq!(failure, "ble_get_services_failed_hresult_80070005");
        assert!(!failure.contains("sensitive"));
    }
}

fn runtime_wait<T: windows::core::RuntimeType>(
    operation: windows_future::IAsyncOperation<T>,
    timeout: Duration,
) -> Result<T, String> {
    runtime_wait_with("runtime_write", operation, timeout, &|| true)
}
fn runtime_wait_with<T: windows::core::RuntimeType>(
    label: &str,
    operation: windows_future::IAsyncOperation<T>,
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> Result<T, String> {
    let until = std::time::Instant::now() + timeout;
    loop {
        if win_at(label, operation.Status())? != windows_future::AsyncStatus::Started {
            return win_at(label, operation.GetResults());
        }
        if !active() {
            let _ = operation.Cancel();
            return Err(format!("ble_{label}_cancelled_or_deadline"));
        }
        if std::time::Instant::now() >= until {
            let _ = operation.Cancel();
            return Err(format!("ble_{label}_timeout"));
        }
        thread::sleep(Duration::from_millis(2));
    }
}
// Runtime has independent notification characteristics; Security-1 CTR is never used here.
const RUNTIME_SERVICE: GUID = GUID::from_u128(0x9f7a1000_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_WRITE: GUID = GUID::from_u128(0x9f7a1001_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_CONTROL: GUID = GUID::from_u128(0x9f7a1002_6d36_4b9a_a3e0_38a02a72b901);
const RUNTIME_AUDIO: GUID = GUID::from_u128(0x9f7a1003_6d36_4b9a_a3e0_38a02a72b901);
// Inspect every UUID, including after a duplicate, so read failures stay visible.
fn select_runtime_service(
    uuids: impl IntoIterator<Item = Result<GUID, String>>,
    match_count: &mut usize,
) -> Result<usize, String> {
    *match_count = 0;
    let mut selected = None;
    for (index, uuid) in uuids.into_iter().enumerate() {
        if uuid? == RUNTIME_SERVICE {
            *match_count += 1;
            selected = Some(index);
        }
    }
    match selected {
        Some(index) if *match_count == 1 => Ok(index),
        _ => Err("ble_runtime_service_missing_or_ambiguous".into()),
    }
}

pub struct RuntimeLink {
    owner: Transport,
    write: Option<GattCharacteristic>,
    handlers: Vec<(GattCharacteristic, i64)>,
    inbox: super::Inbox,
    device_status_token: Option<i64>,
    session_status_token: Option<i64>,
}
impl RuntimeLink {
    pub fn connect(
        target: &Target,
        active: &dyn Fn() -> bool,
        step: &dyn Fn(RuntimeStep),
        generation: u64,
        attempt: u32,
    ) -> Result<Self, String> {
        use windows::Devices::Bluetooth::GenericAttributeProfile::{
            GattCharacteristicProperties as Properties,
            GattClientCharacteristicConfigurationDescriptorValue as Cccd,
            GattValueChangedEventArgs,
        };
        let diagnostic = diagnostic();
        let began = Instant::now();
        if let Some((at, uuids)) = &target.observed {
            eprintln!("[esp32-ble] winrt_connect generation={generation} attempt={attempt} app={} id={} address_type={} advertised_name={} scan_age_ms={} advertised_uuids={uuids:?}",
                env!("CARGO_PKG_VERSION"), target.id, target.address_type.0, target.name, at.elapsed().as_millis());
        }
        let timeout = Duration::from_secs(10);
        let open = if target.address_type == BluetoothAddressType::Unspecified {
            BluetoothLEDevice::FromBluetoothAddressAsync(target.address)
        } else {
            BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
                target.address,
                target.address_type,
            )
        };
        let device = runtime_wait_with(
            "runtime_open",
            win_at("runtime_open", open)?,
            timeout,
            active,
        )?;
        let (inbox, notifications) = super::Inbox::new();
        let mut link = Self {
            owner: Transport {
                device,
                session: None,
                services: Vec::new(),
                endpoints: HashMap::new(),
            },
            write: None,
            handlers: Vec::new(),
            inbox,
            device_status_token: None,
            session_status_token: None,
        };
        let id = win_at("runtime_device_id", link.owner.device.BluetoothDeviceId())?;
        let session = runtime_wait_with(
            "runtime_session",
            win_at("runtime_session", GattSession::FromDeviceIdAsync(&id))?,
            timeout,
            active,
        )?;
        link.owner.session = Some(session.clone());
        if !win_at("runtime_maintain", session.CanMaintainConnection())? {
            return Err("ble_runtime_session_cannot_maintain".into());
        }
        win_at("runtime_maintain", session.SetMaintainConnection(true))?;
        step(RuntimeStep::DeviceOpen);
        let discovery_started = std::time::Instant::now();
        let mut total_service_count = None;
        let mut runtime_match_count = 0;
        let mut discovery_status = None;
        let selected = (|| {
            let result = runtime_wait_with(
                "runtime_service",
                win_at(
                    "runtime_service",
                    link.owner
                        .device
                        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached),
                )?,
                timeout,
                active,
            )?;
            let status = win_at("runtime_service_status", result.Status())?;
            discovery_status = Some(status.0);
            if status != GattCommunicationStatus::Success {
                return Err(gatt_failure(
                    "runtime_service",
                    status,
                    result.ProtocolError().ok().and_then(|e| e.Value().ok()),
                ));
            }
            let services = win_at("runtime_services", result.Services())?;
            let count = win_at("runtime_services_count", services.Size())?;
            total_service_count = Some(count);
            // Own all services before reading UUIDs. Every exit uses Transport::drop,
            // including UUID errors, missing/duplicate Runtime and later failures.
            for index in 0..count {
                link.owner
                    .services
                    .push(win_at("runtime_service_item", services.GetAt(index))?);
            }
            select_runtime_service(
                link.owner
                    .services
                    .iter()
                    .map(|service| win_at("runtime_service_uuid", service.Uuid())),
                &mut runtime_match_count,
            )
        })();
        let outcome = selected
            .as_ref()
            .map(|_| "success")
            .unwrap_or_else(|error| error.as_str());
        let hresult = outcome
            .split("_hresult_")
            .nth(1)
            .unwrap_or(if selected.is_ok() {
                "00000000"
            } else {
                "unavailable"
            });
        eprintln!("[esp32-pairing] ble_runtime discovery generation={generation} attempt={attempt} strategy=all_uncached total_service_count={total_service_count:?} runtime_match_count={runtime_match_count} status={discovery_status:?} hresult={hresult} elapsed_ms={} outcome={outcome}", discovery_started.elapsed().as_millis());
        if diagnostic {
            let uuids: Vec<_> = link
                .owner
                .services
                .iter()
                .map(|service| service.Uuid())
                .collect();
            eprintln!("[esp32-ble] winrt_gatt generation={generation} discovered={uuids:?}");
        }
        let service = &link.owner.services[selected?];
        step(RuntimeStep::Service);
        let result = runtime_wait_with(
            "runtime_characteristics",
            win_at(
                "runtime_characteristics",
                service.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached),
            )?,
            timeout,
            active,
        )?;
        let status = win_at("runtime_characteristics_status", result.Status())?;
        if status != GattCommunicationStatus::Success {
            return Err(gatt_failure(
                "runtime_characteristics",
                status,
                result.ProtocolError().ok().and_then(|e| e.Value().ok()),
            ));
        }
        let mut control = None;
        let mut audio = None;
        for ch in win_at("runtime_characteristic_list", result.Characteristics())? {
            let uuid = win_at("runtime_characteristic_uuid", ch.Uuid())?;
            let properties = win_at(
                "runtime_characteristic_properties",
                ch.CharacteristicProperties(),
            )?;
            if diagnostic {
                eprintln!("[esp32-ble] winrt_characteristic generation={generation} uuid={uuid:?} properties={}", properties.0);
            }
            if uuid == RUNTIME_WRITE && properties.contains(Properties::Write) {
                link.write = Some(ch);
            } else if uuid == RUNTIME_CONTROL && properties.contains(Properties::Notify) {
                control = Some(ch);
            } else if uuid == RUNTIME_AUDIO && properties.contains(Properties::Notify) {
                audio = Some(ch);
            }
        }
        if link.write.is_none() || control.is_none() || audio.is_none() {
            return Err("ble_runtime_service_incomplete".into());
        }
        step(RuntimeStep::Characteristics);
        for (ch, kind, label, milestone) in [
            (
                control.unwrap(),
                1,
                "runtime_control_subscribe",
                RuntimeStep::ControlSubscribed,
            ),
            (
                audio.unwrap(),
                2,
                "runtime_audio_subscribe",
                RuntimeStep::AudioSubscribed,
            ),
        ] {
            let queue = notifications.clone();
            let token = win_at(
                label,
                ch.ValueChanged(&TypedEventHandler::<
                    GattCharacteristic,
                    GattValueChangedEventArgs,
                >::new(move |_, args| {
                    if let Some(args) = args.as_ref() {
                        match args
                            .CharacteristicValue()
                            .map_err(|_| ())
                            .and_then(|b| read(&b).map_err(|_| ()))
                        {
                            Ok(p) => queue.push(kind, p),
                            Err(_) => queue.fail(super::NotificationFault::Read),
                        }
                    }
                    Ok(())
                })),
            )?;
            link.handlers.push((ch.clone(), token));
            let result = runtime_wait_with(
                label,
                win_at(
                    label,
                    ch.WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
                        Cccd::Notify,
                    ),
                )?,
                timeout,
                active,
            )?;
            let status = win_at(label, result.Status())?;
            if status != GattCommunicationStatus::Success {
                return Err(gatt_failure(
                    label,
                    status,
                    result.ProtocolError().ok().and_then(|e| e.Value().ok()),
                ));
            }
            if diagnostic {
                eprintln!("[esp32-ble] winrt_subscription generation={generation} operation={label} status={}", status.0);
            }
            step(milestone);
        }
        let queue = notifications.clone();
        link.device_status_token = Some(win_at(
            "runtime_connection_handler",
            link.owner
                .device
                .ConnectionStatusChanged(&TypedEventHandler::<
                    BluetoothLEDevice,
                    windows::core::IInspectable,
                >::new(move |device, _| {
                    let status = device.as_ref().map(BluetoothLEDevice::ConnectionStatus);
                    if status.as_ref().is_none_or(|s| s.as_ref().map_or(true, |s| {
                        *s != windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected
                    })) {
                        queue.fail(super::NotificationFault::Disconnected);
                        if diagnostic {
                            eprintln!("[esp32-ble] winrt_disconnect generation={generation} elapsed_ms={} result={status:?}", began.elapsed().as_millis());
                        }
                    }
                    Ok(())
                })),
        )?);
        let queue = notifications.clone();
        link.session_status_token=Some(win_at("runtime_session_handler", session.SessionStatusChanged(&TypedEventHandler::<GattSession,windows::Devices::Bluetooth::GenericAttributeProfile::GattSessionStatusChangedEventArgs>::new(move |_,args|{
            let status = args.as_ref().map(|args| args.Status());
            if status.as_ref().is_none_or(|s| s.as_ref().map_or(true, |s| *s != GattSessionStatus::Active)) {
                queue.fail(super::NotificationFault::Disconnected);
                if diagnostic {
                    let reason = args.as_ref().map(|args| args.Error());
                    eprintln!("[esp32-ble] winrt_session_lost generation={generation} elapsed_ms={} status={status:?} reason={reason:?}", began.elapsed().as_millis());
                }
            }
            Ok(())
        })))?);
        while win_at("runtime_session_status", session.SessionStatus())?
            != GattSessionStatus::Active
        {
            if !active() {
                return Err("ble_runtime_session_inactive".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        if win_at(
            "runtime_device_status",
            link.owner.device.ConnectionStatus(),
        )? != windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected
        {
            return Err("ble_runtime_device_disconnected".into());
        }
        if diagnostic {
            eprintln!(
                "[esp32-ble] winrt_session_active generation={generation} elapsed_ms={}",
                began.elapsed().as_millis()
            );
        }
        step(RuntimeStep::SessionActive);
        Ok(link)
    }
    pub fn payload(&self) -> Result<usize, String> {
        Ok(win(self
            .owner
            .session
            .as_ref()
            .ok_or("ble_session_missing")?
            .MaxPduSize())?
        .saturating_sub(3) as usize)
    }
    pub fn wait(&self) -> Result<(), String> {
        self.inbox.wait()
    }
    pub fn receive(&self) -> Result<Option<super::ReceivedFragment>, String> {
        if win(self.owner.device.ConnectionStatus())?
            != windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected
            || win(self
                .owner
                .session
                .as_ref()
                .ok_or("ble_session_missing")?
                .SessionStatus())?
                != GattSessionStatus::Active
        {
            return Err("ble_runtime_disconnected".into());
        }
        self.inbox.receive()
    }
    pub fn writer(&self) -> Result<RuntimeWriter, String> {
        Ok(RuntimeWriter {
            write: self.write.clone().ok_or("ble_write_missing")?,
            session: self.owner.session.clone().ok_or("ble_session_missing")?,
        })
    }
}
impl Drop for RuntimeLink {
    fn drop(&mut self) {
        if let Some(token) = self.device_status_token.take() {
            let _ = self.owner.device.RemoveConnectionStatusChanged(token);
        }
        if let (Some(session), Some(token)) = (
            self.owner.session.as_ref(),
            self.session_status_token.take(),
        ) {
            let _ = session.RemoveSessionStatusChanged(token);
        }

        for (ch, token) in self.handlers.drain(..) {
            let _ = ch.RemoveValueChanged(token);
        }
        self.write = None;
        // Closing service/session/device tears down CCCDs without blocking shutdown on an ATT write.
    }
}

pub struct RuntimeWriter {
    write: GattCharacteristic,
    session: GattSession,
}
impl RuntimeWriter {
    pub fn payload(&self) -> Result<usize, String> {
        Ok(win(self.session.MaxPduSize())?.saturating_sub(3) as usize)
    }
    pub fn write(&self, bytes: &[u8], timeout: Duration) -> Result<(), String> {
        let writer = win(DataWriter::new())?;
        win(writer.WriteBytes(bytes))?;
        let status = runtime_wait(
            win(self
                .write
                .WriteValueWithResultAsync(&win(writer.DetachBuffer())?))?,
            timeout,
        )?;
        let communication = win(status.Status())?;
        if communication != GattCommunicationStatus::Success {
            let protocol = status
                .ProtocolError()
                .ok()
                .and_then(|value| value.Value().ok());
            return Err(format!(
                "ble_runtime_write_failed status={communication:?} protocol={protocol:?}"
            ));
        }
        Ok(())
    }
}
