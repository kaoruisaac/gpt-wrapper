//! macOS BlackHole endpoint identity. BlackHole is
//! installed, updated and removed by the user; GPT Wrapper never bundles,
//! installs or configures it and never changes the system default input or
//! output device.
//!
//! BlackHole is one CoreAudio device with both an output (written here) and
//! an input (captured by the provider WKWebView). It is identified by its
//! stable CoreAudio UID, not by name alone:
//! - candidates: virtual transport, UID starting with "BlackHole", with input
//!   AND output streams (aggregate / multi-output devices are excluded);
//! - exactly one candidate, or exactly one canonical "BlackHole2ch_UID"
//!   among several installed variants; otherwise `blackhole_ambiguous`;
//! - its name must be unique among all CoreAudio devices, because cpal and
//!   the WebView `enumerateDevices()` label refer to it by name.
//! The UID is re-verified every second; removal/replacement revokes audio.
use core_foundation::{base::TCFType, string::CFString};
use coreaudio_sys::*;
use cpal::traits::{DeviceTrait, HostTrait};
use std::{mem::size_of, ptr::null};

pub struct Endpoint {
    pub device: cpal::Device,
    pub capture_label: Option<String>,
    pub identity: Option<String>,
    pub object_id: AudioObjectID,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub object_id: AudioObjectID,
    pub uid: String,
    pub name: String,
    pub virtual_transport: bool,
    pub inputs: bool,
    pub outputs: bool,
}

const CANONICAL_UID: &str = "BlackHole2ch_UID";

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}
fn size_of_property(object: u32, selector: u32, scope: u32) -> Option<u32> {
    let a = address(selector, scope);
    let mut size = 0u32;
    let status = unsafe { AudioObjectGetPropertyDataSize(object, &a, 0, null(), &mut size) };
    (status == 0).then_some(size)
}
fn string_property(object: u32, selector: u32) -> Option<String> {
    let a = address(selector, kAudioObjectPropertyScopeGlobal);
    let mut value: CFStringRef = std::ptr::null();
    let mut size = size_of::<CFStringRef>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &a,
            0,
            null(),
            &mut size,
            (&mut value as *mut CFStringRef).cast(),
        )
    };
    if status != 0 || value.is_null() {
        return None;
    }
    let s = unsafe { CFString::wrap_under_create_rule(value.cast()) };
    Some(s.to_string())
}
fn u32_property(object: u32, selector: u32) -> Option<u32> {
    let a = address(selector, kAudioObjectPropertyScopeGlobal);
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &a,
            0,
            null(),
            &mut size,
            (&mut value as *mut u32).cast(),
        )
    };
    (status == 0).then_some(value)
}

/// All CoreAudio devices (stable identity snapshot; no stream is opened).
pub fn devices() -> Result<Vec<Info>, &'static str> {
    let system = kAudioObjectSystemObject;
    let size = size_of_property(
        system,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )
    .ok_or("enumeration_failed")?;
    let count = size as usize / size_of::<AudioObjectID>();
    if count > 256 {
        return Err("enumeration_failed");
    }
    let mut ids = vec![0 as AudioObjectID; count];
    let mut size = (count * size_of::<AudioObjectID>()) as u32;
    let a = address(
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    );
    let status = unsafe {
        AudioObjectGetPropertyData(system, &a, 0, null(), &mut size, ids.as_mut_ptr().cast())
    };
    if status != 0 {
        return Err("enumeration_failed");
    }
    ids.truncate(size as usize / size_of::<AudioObjectID>());
    ids.into_iter()
        .map(|id| {
            Ok(Info {
                object_id: id,
                uid: string_property(id, kAudioDevicePropertyDeviceUID)
                    .ok_or("enumeration_failed")?,
                name: string_property(id, kAudioObjectPropertyName).ok_or("enumeration_failed")?,
                virtual_transport: u32_property(id, kAudioDevicePropertyTransportType)
                    .ok_or("enumeration_failed")?
                    == kAudioDeviceTransportTypeVirtual,
                inputs: size_of_property(
                    id,
                    kAudioDevicePropertyStreams,
                    kAudioObjectPropertyScopeInput,
                )
                .ok_or("enumeration_failed")?
                    > 0,
                outputs: size_of_property(
                    id,
                    kAudioDevicePropertyStreams,
                    kAudioObjectPropertyScopeOutput,
                )
                .ok_or("enumeration_failed")?
                    > 0,
            })
        })
        .collect()
}

/// Pure selection policy (unit tested with synthetic inventories).
pub fn choose(devices: &[Info]) -> Result<Info, &'static str> {
    let candidates: Vec<&Info> = devices
        .iter()
        .filter(|d| d.uid.starts_with("BlackHole") && d.virtual_transport)
        .collect();
    if candidates.is_empty() {
        return Err("blackhole_missing");
    }
    let complete: Vec<&Info> = candidates
        .iter()
        .copied()
        .filter(|d| d.inputs && d.outputs)
        .collect();
    let chosen = match complete.as_slice() {
        [] => return Err("blackhole_loopback_incomplete"),
        [one] => *one,
        many => {
            let canonical: Vec<&&Info> = many.iter().filter(|d| d.uid == CANONICAL_UID).collect();
            match canonical.as_slice() {
                [one] => **one,
                _ => return Err("blackhole_ambiguous"),
            }
        }
    };
    if devices.iter().filter(|d| d.uid == chosen.uid).count() != 1 {
        return Err("blackhole_ambiguous");
    }
    if chosen.name.is_empty()
        || chosen.name.len() > 128
        || devices.iter().filter(|d| d.name == chosen.name).count() != 1
    {
        return Err("blackhole_name_ambiguous");
    }
    Ok(chosen.clone())
}

pub fn select(host: &cpal::Host) -> Result<Endpoint, &'static str> {
    let chosen = choose(&devices()?)?;
    // Resolve the explicit device, avoiding output_devices() which probes
    // unrelated endpoints. Check the live HAL object as well as its name.
    let device = host
        .devices()
        .map_err(|_| "enumeration_failed")?
        .find(|d| {
            object_id(d) == chosen.object_id && d.name().is_ok_and(|name| name == chosen.name)
        })
        .ok_or("blackhole_output_unavailable")?;
    if !alive(chosen.object_id) {
        return Err("blackhole_output_unavailable");
    }
    Ok(Endpoint {
        device,
        capture_label: Some(chosen.name),
        identity: Some(chosen.uid),
        object_id: chosen.object_id,
    })
}

pub fn object_id(device: &cpal::Device) -> AudioObjectID {
    let cpal::platform::DeviceInner::CoreAudio(device) = device.as_inner();
    device.audio_object_id()
}

fn alive(id: AudioObjectID) -> bool {
    u32_property(id, kAudioDevicePropertyDeviceIsAlive) == Some(1)
}

pub fn matches_endpoint(all: &[Info], identity: &str, label: &str, id: AudioObjectID) -> bool {
    choose(all).is_ok_and(|d| d.uid == identity && d.name == label && d.object_id == id)
}

pub fn still_present(identity: &str, label: &str, id: AudioObjectID) -> bool {
    alive(id) && devices().is_ok_and(|all| matches_endpoint(&all, identity, label, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn info(uid: &str, name: &str, inputs: bool, outputs: bool) -> Info {
        Info {
            object_id: 42,
            uid: uid.into(),
            name: name.into(),
            virtual_transport: true,
            inputs,
            outputs,
        }
    }
    fn speaker() -> Info {
        Info {
            object_id: 1,
            uid: "BuiltInSpeakerDevice".into(),
            name: "Mac mini Speakers".into(),
            virtual_transport: false,
            inputs: false,
            outputs: true,
        }
    }
    #[test]
    fn blackhole_selection_is_by_uid_and_fails_closed() {
        assert_eq!(choose(&[speaker()]).unwrap_err(), "blackhole_missing");
        let bh = info("BlackHole2ch_UID", "BlackHole 2ch", true, true);
        assert_eq!(choose(&[speaker(), bh.clone()]).unwrap(), bh);
        // Output-only or input-only cannot form the loopback pair.
        assert_eq!(
            choose(&[info("BlackHole2ch_UID", "BlackHole 2ch", false, true)]).unwrap_err(),
            "blackhole_loopback_incomplete"
        );
        // A non-virtual device pretending to be BlackHole is ignored.
        let mut fake = bh.clone();
        fake.virtual_transport = false;
        assert_eq!(choose(&[fake]).unwrap_err(), "blackhole_missing");
        // 2ch + 16ch installed: canonical 2ch is chosen.
        let bh16 = info("BlackHole16ch_UID", "BlackHole 16ch", true, true);
        assert_eq!(choose(&[bh16.clone(), bh.clone()]).unwrap(), bh);
        // Only non-canonical variants: ambiguous, never "first one wins".
        let bh64 = info("BlackHole64ch_UID", "BlackHole 64ch", true, true);
        assert_eq!(
            choose(&[bh16.clone(), bh64]).unwrap_err(),
            "blackhole_ambiguous"
        );
        assert_eq!(choose(&[bh16]).unwrap().name, "BlackHole 16ch");
        // Name collision with another device makes the WebView label unsafe.
        let mut twin = speaker();
        twin.name = "BlackHole 2ch".into();
        assert_eq!(choose(&[bh, twin]).unwrap_err(), "blackhole_name_ambiguous");
    }
    #[test]
    fn endpoint_identity_changes_revoke_audio() {
        let bh = info("BlackHole2ch_UID", "BlackHole 2ch", true, true);
        assert!(matches_endpoint(
            &[bh.clone()],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
        assert!(!matches_endpoint(&[], &bh.uid, &bh.name, bh.object_id));
        let mut replacement = bh.clone();
        replacement.object_id += 1;
        assert!(!matches_endpoint(
            &[replacement],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
        let mut changed = bh.clone();
        changed.name = "Renamed BlackHole".into();
        assert!(!matches_endpoint(
            &[changed],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
        let mut changed = bh.clone();
        changed.uid = "BlackHole16ch_UID".into();
        assert!(!matches_endpoint(
            &[changed],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
        assert!(!matches_endpoint(
            &[bh.clone(), bh.clone()],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
        let mut spoof = bh.clone();
        spoof.uid = "HardwareMic".into();
        assert_eq!(choose(&[spoof]).unwrap_err(), "blackhole_missing");
        let mut incomplete = bh.clone();
        incomplete.outputs = false;
        assert!(!matches_endpoint(
            &[incomplete],
            &bh.uid,
            &bh.name,
            bh.object_id
        ));
    }
    #[test]
    #[ignore = "Read-only native HAL probe; requires a macOS audio session"]
    fn real_coreaudio_inventory_and_blackhole_status() {
        // Real CoreAudio HAL enumeration on this Mac; prints identity only.
        let all = devices().unwrap();
        assert!(all.iter().all(|d| !d.uid.is_empty()));
        for d in &all {
            println!(
                "coreaudio uid={} name={} virtual={} in={} out={}",
                d.uid, d.name, d.virtual_transport, d.inputs, d.outputs
            );
        }
        let chosen = choose(&all);
        if let Ok(chosen) = &chosen {
            let selected =
                select(&cpal::default_host()).expect("verified HAL output is enumerated by CPAL");
            assert_eq!(selected.identity.as_deref(), Some(chosen.uid.as_str()));
            assert_eq!(
                selected.capture_label.as_deref(),
                Some(chosen.name.as_str())
            );
        }
        println!("blackhole={:?}", chosen.map(|d| d.uid));
    }
}
