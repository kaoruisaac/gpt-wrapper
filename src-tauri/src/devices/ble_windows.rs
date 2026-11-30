use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use windows::{
    core::GUID,
    Devices::Bluetooth::{
        Advertisement::{
            BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
        },
        BluetoothCacheMode, BluetoothLEDevice,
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
}
pub fn scan() -> Result<Vec<Target>, String> {
    let found = Arc::new(Mutex::new(HashMap::<u64, Target>::new()));
    let shared = found.clone();
    let w = win(BluetoothLEAdvertisementWatcher::new())?;
    win(w.SetScanningMode(
        windows::Devices::Bluetooth::Advertisement::BluetoothLEScanningMode::Active,
    ))?;
    let token = win(w.Received(&TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementReceivedEventArgs,
    >::new(move |_, args| {
        if let Some(a) = args.as_ref() {
            let name = a.Advertisement()?.LocalName()?.to_string();
            if name.starts_with("PROV_GPT_") {
                let address = a.BluetoothAddress()?;
                if let Ok(mut f) = shared.lock() {
                    if f.len() < 64 {
                        f.insert(
                            address,
                            Target {
                                id: format!("{address:012X}"),
                                name,
                                address,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    })))?;
    win(w.Start())?;
    thread::sleep(Duration::from_secs(5));
    let result = win(w.Stop());
    let _ = w.RemoveReceived(token);
    result?;
    let mut out: Vec<_> = found
        .lock()
        .map_err(|_| "ble_scan_lock")?
        .values()
        .cloned()
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}
fn gatt_failure(operation: &str, status: GattCommunicationStatus, protocol: Option<u8>) -> String {
    let att = protocol
        .map(|value| format!("{value:02X}"))
        .unwrap_or_else(|| "none".into());
    format!("ble_{operation}_failed_status_{}_att_{att}", status.0)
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
