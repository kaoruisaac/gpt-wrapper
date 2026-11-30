use objc2::rc::autoreleasepool;
use objc2_core_wlan::CWWiFiClient;
use security_framework::passwords::{generic_password, PasswordOptions};
use serde_json::{json, Value};
use zeroize::Zeroizing;

pub fn recommendation() -> Result<Value, String> {
    Ok(autoreleasepool(|_| {
        // CoreWLAN may withhold the SSID under Location Services policy.
        // The existing wizard still scans on the ESP32 and accepts manual entry.
        let ssid = unsafe { CWWiFiClient::sharedWiFiClient().interface()?.ssidData()? };
        let bytes = ssid.to_vec();
        (1..=32).contains(&bytes.len()).then(|| {
            json!({"ssidHex": super::wire::hex(&bytes), "name": String::from_utf8_lossy(&bytes)})
        })
    })
    .unwrap_or(Value::Null))
}

pub fn password(ssid_hex: &str, consent: bool) -> Result<String, String> {
    if !consent {
        return Err("saved_password_consent_required".into());
    }
    if !(2..=64).contains(&ssid_hex.len()) || ssid_hex.len() % 2 != 0 {
        return Err("invalid_ssid".into());
    }
    let bytes = super::wire::unhex(ssid_hex, ssid_hex.len() / 2)?;
    let account = std::str::from_utf8(&bytes).map_err(|_| "saved_password_use_manual_entry")?;
    let mut options = PasswordOptions::new_generic_password("AirPort", account);
    options.set_description("AirPort network password");
    let password =
        Zeroizing::new(generic_password(options).map_err(|_| "saved_password_use_manual_entry")?);
    std::str::from_utf8(&password)
        .map(str::to_owned)
        .map_err(|_| "saved_password_use_manual_entry".into())
}
