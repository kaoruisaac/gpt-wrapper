//! Authenticated Submit+Switch edges. Device timestamps classify duration;
//! receipt timers never infer a destructive action from a missing release.
use crate::{switch_tabs_gesture::Validator, DesktopAction};
use std::{
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub device: String,
    pub dn: String,
    pub hn: String,
    pub gesture: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Down,
    Up,
    Hold,
    Cancel,
}
struct Active {
    source: Source,
    started: Instant,
    elapsed: u32,
    fired: bool,
    id: u64,
    valid: Validator,
}
#[derive(Default)]
struct Machine {
    current: Option<Active>,
    next_id: u64,
}
impl Machine {
    fn edge(
        &mut self,
        source: Source,
        edge: Edge,
        elapsed: u32,
        now: Instant,
        allowed: bool,
        valid: Validator,
    ) -> (Option<DesktopAction>, Option<u64>) {
        if edge == Edge::Down {
            if !allowed || elapsed != 0 || self.current.is_some() {
                return (None, None);
            }
            self.next_id = self.next_id.wrapping_add(1);
            self.current = Some(Active {
                source,
                started: now,
                elapsed: 0,
                fired: false,
                id: self.next_id,
                valid,
            });
            return (None, Some(self.next_id));
        }
        let Some(active) = self.current.as_mut().filter(|a| a.source == source) else {
            return (None, None);
        };
        // Limit timestamp evidence to the X1 delivery lease and the maximum hold.
        if !allowed
            || edge == Edge::Cancel
            || elapsed < active.elapsed
            || elapsed > 10000
            || now.saturating_duration_since(active.started) >= Duration::from_secs(10)
            || u128::from(elapsed)
                > now.saturating_duration_since(active.started).as_millis() + 1200
            || now.saturating_duration_since(active.started).as_millis() > u128::from(elapsed) + 1200
        {
            self.current = None;
            return (None, None);
        }
        active.elapsed = elapsed;
        let action = if active.fired {
            None
        } else if elapsed >= 400 {
            active.fired = true;
            Some(DesktopAction::HideToTray)
        } else if edge == Edge::Up {
            Some(DesktopAction::CloseTab)
        } else {
            None
        };
        if edge == Edge::Up {
            self.current = None;
        }
        (action, None)
    }
    fn expire(&mut self, id: u64) {
        if self.current.as_ref().is_some_and(|a| a.id == id) {
            self.current = None;
        }
    }
}
#[derive(Default)]
pub struct State(Mutex<Machine>);

#[cfg_attr(not(windows), allow(dead_code))]
pub fn input(app: &AppHandle, source: Source, edge: Edge, elapsed: u32, valid: Validator) {
    let observed = Instant::now();
    let target = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = target.state::<State>();
        let allowed = crate::desktop_action_allowed(&target) && valid();
        let (action, id) = {
            let Ok(mut machine) = state.0.lock() else {
                return;
            };
            if machine.current.as_ref().is_some_and(|a| !(a.valid)()) {
                machine.current = None;
            }
            machine.edge(
                source,
                edge,
                elapsed,
                observed,
                allowed,
                valid,
            )
        };
        if let Some(id) = id {
            let watchdog = target.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(10));
                if let Ok(mut m) = watchdog.state::<State>().0.lock() {
                    m.expire(id);
                }
            });
        }
        if let Some(action) = action {
            if let Err(error) = crate::perform_desktop_action(&target, action) {
                eprintln!("[gpt-wrapper] Submit+Switch {action:?} failed: {error}");
            }
        }
    });
}
pub fn cancel_all(app: &AppHandle) {
    if let Some(state) = app.try_state::<State>() {
        if let Ok(mut m) = state.0.lock() {
            m.current = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn source(gesture: u32) -> Source {
        Source {
            device: "device".into(),
            dn: "dn".into(),
            hn: "hn".into(),
            gesture,
        }
    }
    fn edge(m: &mut Machine, e: Edge, ms: u32, t: Instant) -> Option<DesktopAction> {
        m.edge(source(1), e, ms, t, true, Arc::new(|| true)).0
    }
    #[test]
    fn boundaries_repeats_and_release_races() {
        for duration in [0, 399, 400, 401, 5000] {
            let t = Instant::now();
            let mut m = Machine::default();
            assert_eq!(edge(&mut m, Edge::Down, 0, t), None);
            assert_eq!(edge(&mut m, Edge::Down, 0, t), None);
            let when = t + Duration::from_millis(duration.into());
            assert_eq!(
                edge(&mut m, Edge::Up, duration, when),
                Some(if duration < 400 {
                    DesktopAction::CloseTab
                } else {
                    DesktopAction::HideToTray
                })
            );
            assert_eq!(edge(&mut m, Edge::Up, duration, when), None);
            assert_eq!(edge(&mut m, Edge::Hold, duration, when), None);
        }
        let t = Instant::now();
        let mut m = Machine::default();
        edge(&mut m, Edge::Down, 0, t);
        assert_eq!(
            edge(&mut m, Edge::Hold, 400, t + Duration::from_millis(400)),
            Some(DesktopAction::HideToTray)
        );
        assert_eq!(
            edge(&mut m, Edge::Hold, 5000, t + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            edge(&mut m, Edge::Up, 5000, t + Duration::from_secs(5)),
            None
        );
    }
    #[test]
    fn transport_delay_cannot_turn_short_release_into_long_action() {
        let t = Instant::now();
        let mut m = Machine::default();
        edge(&mut m, Edge::Down, 0, t);
        // No timer may hide merely because Up was delayed past the threshold.
        assert_eq!(
            edge(&mut m, Edge::Hold, 390, t + Duration::from_millis(700)),
            None
        );
        assert_eq!(
            edge(&mut m, Edge::Up, 399, t + Duration::from_millis(900)),
            Some(DesktopAction::CloseTab)
        );
    }
    #[test]
    fn cancelled_invalid_mismatched_and_expired_input_never_acts() {
        let t = Instant::now();
        let mut m = Machine::default();
        let (_, id) = m.edge(source(1), Edge::Down, 0, t, true, Arc::new(|| true));
        assert_eq!(
            m.edge(source(2), Edge::Up, 399, t, true, Arc::new(|| true))
                .0,
            None
        );
        edge(&mut m, Edge::Cancel, 0, t);
        assert_eq!(edge(&mut m, Edge::Up, 400, t), None);
        edge(&mut m, Edge::Down, 0, t);
        m.expire(id.unwrap()); // stale watchdog cannot cancel the next gesture
        assert!(m.current.is_some());
        assert_eq!(
            m.edge(source(1), Edge::Hold, 400, t, false, Arc::new(|| true))
                .0,
            None
        );
        assert!(m.current.is_none());
        edge(&mut m, Edge::Down, 0, t);
        assert_eq!(
            edge(&mut m, Edge::Hold, 400, t + Duration::from_secs(10)),
            None
        );
        assert!(m.current.is_none());
    }
    #[test]
    fn stale_and_future_duration_evidence_is_bounded_by_the_delivery_lease() {
        let t = Instant::now(); let mut m = Machine::default();
        edge(&mut m, Edge::Down, 0, t);
        assert_eq!(edge(&mut m, Edge::Up, 399, t + Duration::from_millis(1600)), None);
        assert!(m.current.is_none());
        edge(&mut m, Edge::Down, 0, t);
        assert_eq!(edge(&mut m, Edge::Hold, 1201, t), None);
        assert!(m.current.is_none());
    }

}
