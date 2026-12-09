//! Host opt-in and structured metadata only. Callers must use typed or
//! allowlisted page values and must never pass a browser device ID or PCM.
use serde_json::{json, Value};
use std::sync::OnceLock;

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GPTW_AUDIO_DIAGNOSTICS").as_deref() == Ok("1"))
}

pub fn log(event: &str, fields: Value) {
    if enabled() {
        eprintln!(
            "[gptw-audio] {}",
            json!({"event": event, "platform": std::env::consts::OS, "data": fields})
        );
    }
}
