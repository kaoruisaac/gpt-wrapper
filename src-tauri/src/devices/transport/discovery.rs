//! BLE scan policy and opt-in timing. No device identifiers, addresses or wire data in logs.
use super::{Duration, Instant, RuntimeStep};
use std::sync::OnceLock;

pub(super) fn timing() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("GPTW_BLE_TIMING").is_some_and(|v| v == "1"))
}

// Keep the existing linear retry policy. An explicit retry or a verified
// loss wakes the worker once. An unsuccessful attempt never resets the delay.
pub(super) struct Schedule {
    pub next: Instant,
    delay: u64,
}
impl Schedule {
    pub(super) fn immediate(now: Instant) -> Self {
        Self {
            next: now,
            delay: 5,
        }
    }

    pub(super) fn after_scan(&mut self, now: Instant) {
        self.next = now + Duration::from_secs(self.delay);
        self.delay = (self.delay + 5).min(30);
    }

    pub(super) fn wait(
        &self,
        candidate: Option<Instant>,
        enrolling: bool,
        now: Instant,
    ) -> Option<Duration> {
        if enrolling {
            return Some(Duration::from_millis(100));
        }
        let remaining = candidate
            .unwrap_or(self.next)
            .saturating_duration_since(now);
        (!remaining.is_zero()).then_some(remaining.min(Duration::from_secs(1)))
    }
}

// One window per missing device, spanning scan misses, GATT failures and backoff.
// Only a previously usable route can start a recovery window.
#[derive(Clone, Copy)]
pub(super) struct Window {
    began: Instant,
    kind: &'static str,
    attempts: u32,
}

impl Window {
    pub(super) fn new(began: Instant, kind: &'static str) -> Self {
        Self {
            began,
            kind,
            attempts: 0,
        }
    }

    // Full scans preserve candidate rotation and multi-device discovery after a
    // failed connection. Shortening a scan never changes its eligibility rules.
    pub(super) fn target<'a>(
        mut missing: impl Iterator<Item = (&'a str, &'a Self)>,
    ) -> Option<String> {
        let (id, window) = missing.next()?;
        if window.attempts > 0 || missing.next().is_some() {
            return None;
        }
        Some(format!("GPTW_BLE_{}", id.get(6..)?))
    }

    pub(super) fn start(&mut self, scan: Instant, generation: u64) -> Attempt {
        self.attempts = self.attempts.saturating_add(1);
        Attempt {
            window: *self,
            scan,
            generation,
            ready: OnceLock::new(),
        }
    }
}

pub(super) struct Attempt {
    window: Window,
    scan: Instant,
    generation: u64,
    ready: OnceLock<Instant>,
}

impl Attempt {
    pub(super) fn step(&self, step: RuntimeStep) {
        if timing() {
            self.log(format_args!("{step:?}"), Instant::now());
        }
    }

    fn log(&self, event: impl std::fmt::Display, now: Instant) {
        let w = self.window;
        eprintln!(
            "[ble-timing] kind={} generation={} attempt={} event={} scan_ms={} total_ms={}",
            w.kind,
            self.generation,
            w.attempts,
            event,
            now.saturating_duration_since(self.scan).as_millis(),
            now.saturating_duration_since(w.began).as_millis()
        );
    }

    pub(super) fn ready(&self, now: Instant) {
        if self.ready.set(now).is_ok() && timing() {
            self.log("Ready", now);
        }
    }

    pub(super) fn is_online(&self) -> bool {
        self.ready.get().is_some()
    }

    pub(super) fn retired(&self, detected: Instant) -> bool {
        let was_online = self.is_online();
        if timing() {
            self.log(if was_online { "Lost" } else { "Failed" }, detected);
        }
        was_online
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lost_ready_generation_preempts_backoff_but_not_pairing_or_enrollment() {
        let now = Instant::now();
        let mut s = Schedule::immediate(now);
        let mut t = now;
        for delay in [5, 10, 15, 20, 25, 30, 30] {
            s.after_scan(t);
            assert_eq!(s.next - t, Duration::from_secs(delay));
            t = s.next;
        }
        let detected = t - Duration::from_secs(29);
        assert_eq!(s.wait(None, false, detected), Some(Duration::from_secs(1)));
        s = Schedule::immediate(detected);
        assert_eq!(s.wait(None, false, detected), None);
        let pairing = detected + Duration::from_millis(300);
        assert_eq!(
            s.wait(Some(pairing), false, detected),
            Some(Duration::from_millis(300))
        );
        assert!(s.wait(None, true, detected).is_some());
        s.after_scan(detected);
        assert_eq!(s.next - detected, Duration::from_secs(5));
    }

    #[test]
    fn only_one_missing_target_and_full_fallback_after_failed_open() {
        let now = Instant::now();
        let mut w = Window::new(now, "initial");
        let one = ("AABBCCDDEEFF", &w);
        assert_eq!(
            Window::target([one].into_iter()).as_deref(),
            Some("GPTW_BLE_DDEEFF")
        );
        assert!(Window::target([one, ("000000DDEEFF", &w)].into_iter()).is_none());
        assert!(Window::target(std::iter::empty()).is_none());
        let failed = w.start(now, 1);
        assert!(!failed.retired(now));
        assert!(Window::target([("AABBCCDDEEFF", &w)].into_iter()).is_none());
    }
}
