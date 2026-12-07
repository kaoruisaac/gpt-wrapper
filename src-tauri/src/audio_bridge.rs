//! Settings contract derived from the bridge's existing status and readiness.
use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioBridge {
    pub platform: &'static str,
    pub driver: Option<&'static str>,
    pub status: &'static str,
    pub reason: Option<String>,
}

impl Default for AudioBridge {
    fn default() -> Self {
        Self::current("Starting", false, false)
    }
}

impl AudioBridge {
    pub fn current(raw: &str, ready: bool, recheck: bool) -> Self {
        let platform = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "unsupported"
        };
        Self::from_state(platform, raw, ready, recheck)
    }

    pub fn from_state(platform: &'static str, raw: &str, ready: bool, recheck: bool) -> Self {
        let driver = match platform {
            "windows" => Some("vb-cable"),
            "macos" => Some("blackhole-2ch"),
            _ => None,
        };
        let (status, reason) = if driver.is_none() {
            ("error", Some("unsupported_platform"))
        } else if recheck || raw == "Starting" {
            ("checking", None)
        } else if raw == "Ready" && ready {
            ("ready", None)
        } else if raw == "Ready" {
            ("error", Some("callback_stalled"))
        } else {
            let reason = raw.strip_prefix("Unavailable: ").unwrap_or(raw);
            let missing = (platform == "macos" && reason == "blackhole_missing")
                || (platform == "windows" && reason == "cable_missing");
            (
                if missing { "not_installed" } else { "error" },
                Some(reason),
            )
        };
        Self {
            platform,
            driver,
            status,
            reason: reason.map(str::to_owned),
        }
    }
}

pub fn official_url(url: &str) -> bool {
    matches!(
        url,
        "https://vb-audio.com/Cable/" | "https://existential.audio/blackhole/"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_status_contract_is_fail_closed() {
        for (platform, driver, missing) in [
            ("windows", "vb-cable", "cable_missing"),
            ("macos", "blackhole-2ch", "blackhole_missing"),
        ] {
            for (raw, ready, recheck, status, reason) in [
                ("Starting", false, false, "checking", None),
                ("Ready", true, false, "ready", None),
                ("Ready", true, true, "checking", None),
                ("Ready", false, false, "error", Some("callback_stalled")),
                (missing, false, false, "not_installed", Some(missing)),
                (
                    "Unavailable: enumeration_failed",
                    false,
                    false,
                    "error",
                    Some("enumeration_failed"),
                ),
                ("new_reason", false, false, "error", Some("new_reason")),
            ] {
                let value =
                    serde_json::to_value(AudioBridge::from_state(platform, raw, ready, recheck))
                        .unwrap();
                assert_eq!(
                    value,
                    serde_json::json!({"platform":platform,"driver":driver,"status":status,"reason":reason})
                );
            }
            for reason in [
                "cable_input_missing",
                "cable_output_missing",
                "cable_ambiguous",
                "blackhole_ambiguous",
                "blackhole_loopback_incomplete",
                "endpoint_changed",
                "format_failed",
                "48khz_unavailable",
                "worker_failed",
            ] {
                assert_eq!(
                    AudioBridge::from_state(platform, reason, true, false).status,
                    "error"
                );
            }
        }
        let unsupported = AudioBridge::from_state("unsupported", "Ready", true, false);
        assert_eq!(unsupported.driver, None);
        assert_eq!(unsupported.status, "error");
        assert_eq!(unsupported.reason.as_deref(), Some("unsupported_platform"));
    }
    #[test]
    fn downloads_are_exact_official_urls() {
        assert!(official_url("https://vb-audio.com/Cable/"));
        assert!(official_url("https://existential.audio/blackhole/"));
        for url in [
            "https://evil.test/",
            "https://vb-audio.com/Cable/?redirect=evil",
            "file:///etc/passwd",
            "https://existential.audio.evil/blackhole/",
        ] {
            assert!(!official_url(url));
        }
    }
}
