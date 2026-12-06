//! Pure host arbitration of authenticated GPIO evidence. No arrival-time gestures.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const WINDOW: u64 = 100;
const LONG: u64 = 400;
pub const DELIVERY: Duration = Duration::from_millis(1200);
const WATCHDOG: Duration = Duration::from_secs(10);
const BUFFER: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub edge: bool,
    pub water: u32,
    pub time: u32,
    // Debounced PTT, Submit, Switch; bit 3 is a raw safety inhibit.
    pub mask: u8,
}

impl Evidence {
    pub fn parse(action: &str) -> Option<Self> {
        let mut p = action.split(':');
        let edge = match p.next()? {
            "BUTTON_EDGE" => true,
            "BUTTON_STATE" | "BUTTON_BASELINE" | "BUTTON_SAMPLE" => false,
            _ => return None,
        };
        fn n(s: &str) -> Option<u32> {
            let n = s.parse::<u32>().ok()?;
            (n.to_string() == s).then_some(n)
        }
        let e = Self {
            edge,
            water: n(p.next()?)?,
            time: n(p.next()?)?,
            mask: u8::try_from(n(p.next()?)?).ok()?,
        };
        (p.next().is_none() && e.mask < 16 && e.water < 0xffff_fff0 && (!edge || e.water > 0))
            .then_some(e)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Submit,
    Cycle,
    Create,
    Close,
    Hide,
    ToggleProvider,
}

#[derive(Clone, Copy, Default)]
pub struct Context {
    pub seq: u32,
    pub press: u32,
    pub talking: bool,
}

#[derive(Clone, Copy)]
struct Sample {
    evidence: Evidence,
    context: Context,
    received: Instant,
    generation: u64,
}

#[derive(Default)]
pub struct Decision {
    pub actions: Vec<(Action, Context)>,
    pub ptt_ready: Option<(Context, Instant)>,
    pub triple: bool,
    pub last_begin: Option<u32>,
    pub latest: Option<Context>,
    pub ordinary_barrier: Option<u32>,
}
#[derive(Default)]
enum Phase {
    #[default]
    Drain,
    Idle,
    Single {
        key: u8,
        down: u64,
        fired: bool,
    },
    Combo {
        down: u64,
        fired: bool,
    },
}
#[derive(Default)]
struct Gesture {
    phase: Phase,
    mask: u8,
    began: Option<Instant>,
    first: Option<(u64, Instant)>,
    triple: bool,
    rearm: bool,
}
impl Gesture {
    fn cancel(&mut self) {
        self.phase = Phase::Drain;
        self.began = None;
        self.first = None;
        self.triple = false;
        self.rearm = false;
    }

    fn arbitrate(
        &mut self,
        t: u64,
        mask: u8,
        now: Instant,
        seq: u32,
        result: &mut Decision,
    ) -> bool {
        let keys = mask & 7;
        let previous = self.mask & 7;
        if self.triple {
            result.triple = true;
            if mask == 0 {
                self.triple = false;
                self.first = None;
                self.rearm = true;
                return true;
            }
            if previous == 0 && keys != 0 {
                self.cancel();
            }
            return false;
        }
        if keys == 0 {
            if previous != 0 {
                self.first = None;
            }
            self.rearm |= mask == 0;
        } else if self.rearm && (previous == 0 || previous & keys == 0) {
            self.first = Some((t, now));
            result.last_begin = Some(seq);
        }
        if keys == 7 && mask & 8 != 0 && self.first.is_some_and(|(first, _)| t - first <= WINDOW) {
            self.triple = true;
            result.triple = true;
        }
        false
    }
    fn advance(&mut self, t: u64, out: &mut Vec<Action>) {
        match &mut self.phase {
            Phase::Single { key, down, fired } if !*fired => {
                // Strictly beyond the inclusive 100ms overlap window.
                if (*key == 2 && t - *down > WINDOW) || (*key == 4 && t - *down >= LONG) {
                    out.push(if *key == 2 {
                        Action::Submit
                    } else {
                        Action::Create
                    });
                    *fired = true;
                }
            }
            Phase::Combo { down, fired } if !*fired && t - *down >= LONG => {
                out.push(Action::Hide);
                *fired = true;
            }
            _ => {}
        }
    }
    fn sample(&mut self, t: u64, mask: u8, edge: bool, now: Instant) -> Vec<Action> {
        let mut out = vec![];
        if mask & 9 != 0 {
            self.mask = mask;
            self.phase = Phase::Drain;
            self.began = None;
            return out;
        }
        let keys = mask & 6;
        if !edge {
            if matches!(self.phase, Phase::Drain) && keys == 0 {
                self.phase = Phase::Idle;
            }
            self.advance(t, &mut out);
            self.mask = mask;
            return out;
        }
        let previous = self.mask & 6;
        self.mask = mask;
        match &mut self.phase {
            Phase::Drain => {
                if keys == 0 {
                    self.phase = Phase::Idle;
                }
            }
            Phase::Idle => self.start(t, keys, now),
            Phase::Single { key, down, fired } => {
                if keys == 6 {
                    if t - *down <= WINDOW && !*fired {
                        self.phase = Phase::Combo {
                            down: t,
                            fired: false,
                        };
                    } else {
                        // Evidence of the prior state strictly before this edge can
                        // finish a single, but the overlapping input is suppressed.
                        if *key == 2 {
                            self.advance(t, &mut out);
                        } else if t > *down {
                            self.advance(t - 1, &mut out);
                        }
                        self.cancel();
                    }
                } else if keys & *key == 0 {
                    if !*fired {
                        out.push(if *key == 2 {
                            Action::Submit
                        } else if t - *down >= LONG {
                            Action::Create
                        } else {
                            Action::Cycle
                        });
                    }
                    self.start(t, keys, now);
                } else if previous != keys {
                    self.cancel();
                } else {
                    self.advance(t, &mut out);
                }
            }
            Phase::Combo { down, fired } => {
                if keys != 6 {
                    if !*fired {
                        out.push(if t - *down >= LONG {
                            Action::Hide
                        } else {
                            Action::Close
                        });
                    }
                    self.cancel();
                    if keys == 0 {
                        self.phase = Phase::Idle;
                    }
                } else {
                    self.advance(t, &mut out);
                }
            }
        }
        if keys == 0 {
            self.began = None;
        }
        out
    }
    fn start(&mut self, t: u64, keys: u8, now: Instant) {
        self.phase = match keys {
            0 => Phase::Idle,
            6 => Phase::Combo {
                down: t,
                fired: false,
            },
            key => Phase::Single {
                key,
                down: t,
                fired: false,
            },
        };
        self.began = (keys != 0).then_some(now);
    }
}

#[derive(Default)]
pub struct Stream {
    gesture: Gesture,
    water: Option<u32>,
    time: u32,
    elapsed: u64,
    anchor: Option<Instant>,
    edges: BTreeMap<u32, Sample>,
    snapshot: Option<Sample>,
    gap: Option<Instant>,
    // Rotates the UI authorization token on every safety cancellation.
    pub generation: u64,
    pub desynchronized: bool,
}
impl Stream {
    pub fn cancel(&mut self) {
        self.gesture.cancel();
        self.generation = self.generation.wrapping_add(1);
    }
    pub fn tick(&mut self, now: Instant) {
        if self
            .gesture
            .began
            .into_iter()
            .chain(self.gesture.first.map(|(_, at)| at))
            .any(|t| now.saturating_duration_since(t) >= WATCHDOG)
        {
            self.cancel();
        }
        if self
            .gap
            .is_some_and(|t| now.saturating_duration_since(t) >= DELIVERY)
        {
            self.cancel();
            // A new authenticated session is the recovery barrier. A cached
            // released snapshot cannot rearm delayed pre-cancellation input.
            self.desynchronized = true;
            self.snapshot = None;
            self.edges.clear();
            self.gap = None;
        }
    }
    fn baseline(&mut self, e: Evidence, at: Instant) {
        self.water = Some(e.water);
        self.time = e.time;
        self.elapsed = 0;
        self.anchor = Some(at);
        self.gesture.mask = e.mask;
        self.gesture.cancel();
        if e.mask == 0 {
            self.gesture.phase = Phase::Idle;
            self.gesture.rearm = true;
        }
    }
    fn apply(&mut self, sample: Sample, now: Instant, result: &mut Decision) {
        let Sample {
            evidence: e,
            context,
            received,
            generation,
        } = sample;
        let delta = e.time.wrapping_sub(self.time);
        let elapsed = self.elapsed + u64::from(delta);
        let host = now
            .saturating_duration_since(self.anchor.unwrap())
            .as_millis();
        if delta > 1200
            || now.saturating_duration_since(received) >= DELIVERY
            || u128::from(elapsed).abs_diff(host) > 1200
            || (!e.edge && e.mask != self.gesture.mask)
            || (e.edge && e.mask == self.gesture.mask)
        {
            self.cancel();
            self.desynchronized = true;
            return;
        }
        self.time = e.time;
        self.elapsed = elapsed;
        if generation != self.generation {
            self.gesture.mask = e.mask;
            self.gesture.cancel();
            *result = Decision::default();
            return;
        }
        let expired = match self.gesture.phase {
            Phase::Single { down, .. } | Phase::Combo { down, .. } => elapsed - down >= 10000,
            _ => false,
        };
        if expired
            || self
                .gesture
                .first
                .is_some_and(|(first, _)| elapsed - first >= 10000)
        {
            self.cancel();
        }
        let toggle = self
            .gesture
            .arbitrate(elapsed, e.mask, received, context.seq, result);
        result.latest = Some(context);
        result.ptt_ready = None;
        if e.mask & 9 != 0 {
            result.ordinary_barrier = Some(context.seq);
        }
        if self.gesture.triple || toggle {
            self.gesture.phase = if toggle { Phase::Idle } else { Phase::Drain };
            self.gesture.began = None;
            self.gesture.mask = e.mask;
            if toggle {
                result.actions.push((Action::ToggleProvider, context));
            }
        } else {
            if context.talking
                && e.mask & 11 == 9
                && self
                    .gesture
                    .first
                    .is_some_and(|(first, _)| elapsed - first > WINDOW)
            {
                result.ptt_ready = Some((context, received));
            }
            result.actions.extend(
                self.gesture
                    .sample(elapsed, e.mask, e.edge, now)
                    .into_iter()
                    .map(|action| (action, context)),
            );
        }
        // Refresh the clock anchor only at a proven all-released boundary.
        // This bounds oscillator drift over long idle sessions, without moving
        // the timestamp origin or thresholds of an active gesture.
        if e.mask == 0 {
            self.elapsed = 0;
            self.anchor = Some(now);
        }
    }
    #[cfg(test)]
    fn input(&mut self, e: Evidence, now: Instant, allowed: bool) -> Vec<Action> {
        self.input_context(e, Context::default(), now, now, allowed)
            .actions
            .into_iter()
            .map(|(action, _)| action)
            .collect()
    }

    pub fn input_context(
        &mut self,
        e: Evidence,
        context: Context,
        now: Instant,
        received: Instant,
        allowed: bool,
    ) -> Decision {
        let generation = self.generation;
        self.tick(now);
        if self.desynchronized {
            return Decision::default();
        }
        if !allowed {
            self.cancel();
        }
        let sample = Sample {
            evidence: e,
            context,
            received,
            generation,
        };
        if self.water.is_none() {
            // Only the initial watermark-zero snapshot establishes session origin.
            // If lost, wait boundedly and resync without replaying startup input.
            if !e.edge && e.water == 0 {
                self.baseline(e, received);
            } else {
                self.gap.get_or_insert(now);
                if !e.edge {
                    self.snapshot = Some(sample);
                } else if self.edges.len() < BUFFER {
                    self.edges.entry(e.water).or_insert(sample);
                }
                return Decision::default();
            }
        }
        let water = self.water.unwrap();
        if e.water < water || (e.edge && e.water == water) {
            return Decision::default();
        }
        if e.edge {
            if self.edges.len() >= BUFFER {
                self.cancel();
                self.desynchronized = true;
                return Decision::default();
            }
            self.edges.entry(e.water).or_insert(sample);
        } else if e.time.wrapping_sub(self.time) < 0x8000_0000
            && self.snapshot.is_none_or(|sample| {
                let s = sample.evidence;
                e.water > s.water
                    || (e.water == s.water && e.time.wrapping_sub(s.time) < 0x8000_0000)
            })
        {
            self.snapshot = Some(sample);
        }
        let mut out = Decision::default();
        while let Some(edge) = self.edges.remove(&(self.water.unwrap() + 1)) {
            self.water = Some(edge.evidence.water);
            self.apply(edge, now, &mut out);
            if self.desynchronized {
                break;
            }
        }
        if self
            .snapshot
            .is_some_and(|s| s.evidence.water <= self.water.unwrap())
        {
            let sample = self.snapshot.take().unwrap();
            let s = sample.evidence;
            if s.water == self.water.unwrap() && s.time.wrapping_sub(self.time) < 0x8000_0000 {
                self.apply(sample, now, &mut out);
            }
        }
        if !self.edges.is_empty() || self.snapshot.is_some() {
            self.gap.get_or_insert(now);
        } else {
            self.gap = None;
        }
        if !allowed {
            self.cancel();
        }
        if generation != self.generation {
            return Decision::default();
        }
        out
    }

    pub fn triple_pending(&self) -> bool {
        self.gesture.triple
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct F {
        s: Stream,
        host: Instant,
        water: u32,
    }
    impl F {
        fn new() -> Self {
            let mut f = Self {
                s: Stream::default(),
                host: Instant::now(),
                water: 0,
            };
            assert!(f.send(false, 0, 0, 0, 0).is_empty());
            f
        }
        fn send(
            &mut self,
            edge: bool,
            water: u32,
            time: u32,
            mask: u8,
            arrival: u64,
        ) -> Vec<Action> {
            self.s.input(
                Evidence {
                    edge,
                    water,
                    time,
                    mask,
                },
                self.host + Duration::from_millis(arrival),
                true,
            )
        }
        fn edge(&mut self, time: u32, mask: u8) -> Vec<Action> {
            if self.s.gesture.mask == mask {
                return self.state(time, mask);
            }
            self.water += 1;
            self.send(true, self.water, time, mask, time.into())
        }
        fn state(&mut self, time: u32, mask: u8) -> Vec<Action> {
            self.send(false, self.water, time, mask, time.into())
        }
    }
    #[test]
    fn adaptive_idle_tolerates_one_lost_sample_and_resyncs_on_excess_gap() {
        let mut f = F::new();
        assert!(f.state(500, 0).is_empty());
        assert!(f.state(1500, 0).is_empty()); // 1000 ms since the last evidence
        assert!(!f.s.desynchronized);
        f.s.tick(f.host + Duration::from_millis(2999));
        assert!(!f.s.desynchronized); // optional loss alone did not schedule a timeout
        assert!(f.state(3000, 0).is_empty());
        assert!(f.s.desynchronized);
        assert!(f.edge(3025, 2).is_empty());
    }

    #[test]
    fn adaptive_held_evidence_advances_submit_and_switch_without_release() {
        for (key, expected) in [(2, Action::Submit), (4, Action::Create)] {
            let mut f = F::new();
            assert!(f.state(500, 0).is_empty());
            assert!(f.edge(510, key).is_empty());
            for delta in [25, 50, 75, 100, 125, 225, 325, 425] {
                let actions = f.state(510 + delta, key);
                if delta == if key == 2 { 125 } else { 425 } {
                    assert_eq!(actions, vec![expected]);
                } else {
                    assert!(actions.is_empty());
                }
            }
            assert!(f.edge(950, 0).is_empty());
        }
    }

    #[test]
    fn received_timestamp_cannot_be_refreshed_by_processing_backlog() {
        let mut f = F::new();
        let packet = Evidence {
            edge: true,
            water: 1,
            time: 100,
            mask: 2,
        };
        let received = f.host + Duration::from_millis(100);
        let processed = received + DELIVERY;
        let decisions =
            f.s.input_context(packet, Context::default(), processed, received, true);
        assert!(decisions.actions.is_empty());
        assert!(f.s.desynchronized);
    }

    #[test]
    fn both_orders_inclusive_overlap_and_duration_boundaries() {
        for first in [2, 4] {
            for gap in [0, 99, 100] {
                for duration in [0, 399, 400, 401] {
                    for release in [0, 2, 4] {
                        let mut f = F::new();
                        assert_eq!(f.edge(10, first), vec![]);
                        assert_eq!(f.edge(10 + gap, 6), vec![]);
                        assert_eq!(
                            f.edge(10 + gap + duration, release),
                            vec![if duration < 400 {
                                Action::Close
                            } else {
                                Action::Hide
                            }]
                        );
                        assert!(f.edge(500 + gap, 0).is_empty());
                        assert!(f.edge(600 + gap, 2).is_empty());
                        assert_eq!(f.edge(610 + gap, 0), vec![Action::Submit]);
                    }
                }
            }
        }
    }
    #[test]
    fn atomic_simultaneous_down_and_long_is_once_until_both_released() {
        for release in [0, 2, 4] {
            let mut f = F::new();
            assert!(f.edge(10, 6).is_empty());
            assert!(f.state(409, 6).is_empty());
            assert_eq!(f.state(410, 6), vec![Action::Hide]);
            assert!(f.state(411, 6).is_empty());
            assert!(f.edge(500, release).is_empty());
            if release != 0 {
                assert!(f.edge(501, 6).is_empty());
                assert!(f.edge(502, release).is_empty());
            }
            assert!(f.edge(503, 0).is_empty());
        }
    }
    #[test]
    fn singles_early_release_and_no_overlap_in_same_sample() {
        let mut f = F::new();
        assert!(f.edge(10, 2).is_empty());
        assert_eq!(f.edge(20, 4), vec![Action::Submit]);
        assert_eq!(f.edge(30, 2), vec![Action::Cycle]);
        assert_eq!(f.edge(40, 0), vec![Action::Submit]);
        assert!(f.edge(50, 4).is_empty());
        assert_eq!(f.edge(449, 0), vec![Action::Cycle]);
        assert!(f.edge(450, 4).is_empty());
        assert_eq!(f.edge(850, 0), vec![Action::Create]);
    }
    #[test]
    fn held_submit_waits_for_proven_window_and_switch_uses_own_down() {
        let mut f = F::new();
        f.edge(10, 2);
        assert!(f.state(110, 2).is_empty()); // 100ms is still eligible for a combo
        assert_eq!(f.state(111, 2), vec![Action::Submit]);
        assert!(f.state(500, 2).is_empty());
        assert!(f.edge(501, 0).is_empty());
        f.edge(510, 4);
        assert!(f.state(909, 4).is_empty());
        assert_eq!(f.state(910, 4), vec![Action::Create]);
        assert!(f.edge(911, 0).is_empty());
    }
    #[test]
    fn late_overlap_suppresses_remainder_without_undo_or_delayed_submit() {
        for first in [2, 4] {
            let mut f = F::new();
            f.edge(10, first);
            assert_eq!(
                f.edge(111, 6),
                if first == 2 {
                    vec![Action::Submit]
                } else {
                    vec![]
                }
            );
            assert!(f.state(600, 6).is_empty());
            assert!(f.edge(610, 2).is_empty());
            assert!(f.edge(620, 6).is_empty());
            assert!(f.edge(630, 0).is_empty());
            f.edge(640, 4);
            assert_eq!(f.edge(650, 0), vec![Action::Cycle]);
        }
        let mut f = F::new();
        f.edge(10, 2);
        assert_eq!(f.state(111, 2), vec![Action::Submit]);
        assert!(f.edge(112, 6).is_empty());
        assert!(f.edge(113, 0).is_empty());
    }
    #[test]
    fn short_release_arriving_late_stays_short_and_repeat_never_acts() {
        for key in [4, 6] {
            let mut f = F::new();
            f.edge(10, key);
            let result = if key == 4 {
                Action::Cycle
            } else {
                Action::Close
            };
            assert_eq!(f.send(true, 2, 409, 0, 1000), vec![result]);
            assert!(f.send(true, 2, 409, 0, 1100).is_empty());
            assert!(f.send(false, 1, 400, key, 1100).is_empty());
        }
    }
    #[test]
    fn snapshot_before_edges_cannot_guess_missing_second_down_or_up() {
        let mut f = F::new();
        f.edge(10, 2);
        assert!(f.send(false, 2, 500, 6, 500).is_empty());
        assert!(f.send(false, 1, 120, 2, 501).is_empty());
        // Recover the second key at its physical 100ms boundary, not arrival time.
        assert!(f.send(true, 2, 110, 6, 600).is_empty());
        assert_eq!(f.send(false, 2, 510, 6, 610), vec![Action::Hide]);
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f.send(false, 2, 500, 0, 500).is_empty()); // Up missing
        assert_eq!(f.send(true, 2, 409, 0, 600), vec![Action::Close]);
    }
    #[test]
    fn both_sides_of_window_are_classified_by_device_time_under_reordering() {
        for gap in [100, 101] {
            for first in [2, 4] {
                let mut f = F::new();
                assert!(f.send(true, 2, 10 + gap, 6, 200).is_empty());
                let result = f.send(true, 1, 10, first, 300);
                assert_eq!(
                    result,
                    if gap == 101 && first == 2 {
                        vec![Action::Submit]
                    } else {
                        vec![]
                    }
                );
                assert_eq!(
                    f.send(true, 3, 210, 0, 400),
                    if gap == 100 {
                        vec![Action::Close]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }
    #[test]
    fn gap_timeout_cancels_without_replay_and_recovers_on_new_session() {
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f.send(false, 3, 600, 0, 600).is_empty());
        let generation = f.s.generation;
        f.s.tick(f.host + Duration::from_millis(1800));
        assert_ne!(f.s.generation, generation);
        assert!(f.s.desynchronized);
        // Even a cached released snapshot cannot arm old delayed gestures.
        for (water, time, mask) in [(2, 409, 0), (4, 610, 2), (5, 620, 0)] {
            assert!(f.send(true, water, time, mask, 1801).is_empty());
        }
        // Receiver drops this Peer. Firmware permission expiry rotates nonces;
        // the following stream belongs to that new authenticated session.
        f.s = Stream::default();
        assert!(f.send(false, 0, 1810, 6, 1810).is_empty());
        assert!(f.send(true, 1, 1820, 0, 1820).is_empty());
        assert!(f.send(true, 2, 1830, 2, 1830).is_empty());
        assert_eq!(f.send(true, 3, 1840, 0, 1840), vec![Action::Submit]);
    }

    #[test]
    fn startup_reordered_baseline_and_reconnect_held_never_replay() {
        let mut f = F::new();
        f.s = Stream::default();
        assert!(f.send(true, 1, 10, 2, 10).is_empty());
        assert!(f.send(false, 0, 0, 0, 20).is_empty());
        assert_eq!(f.send(true, 2, 20, 0, 30), vec![Action::Submit]);
        f.s = Stream::default();
        assert!(f.send(false, 0, 100, 6, 100).is_empty());
        assert!(f.send(false, 0, 500, 6, 500).is_empty());
        assert!(f.send(true, 1, 501, 0, 501).is_empty());
        assert!(f.send(true, 2, 510, 6, 510).is_empty());
        assert_eq!(f.send(true, 3, 520, 0, 520), vec![Action::Close]);
    }
    #[test]
    fn safety_ptt_permission_reset_and_cancel_cannot_revive_pending() {
        for mask in [1, 3, 7, 8, 14, 15] {
            let mut f = F::new();
            f.edge(10, 6);
            assert!(f.edge(410, mask).is_empty());
            assert!(f.edge(420, 6).is_empty());
            assert!(f.edge(430, 0).is_empty());
            f.edge(440, 2);
            assert_eq!(f.edge(450, 0), vec![Action::Submit]);
        }
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f
            .s
            .input(
                Evidence {
                    edge: false,
                    water: 1,
                    time: 410,
                    mask: 6
                },
                f.host + Duration::from_millis(410),
                false
            )
            .is_empty());
        assert!(f.edge(420, 0).is_empty());
    }
    #[test]
    fn watchdog_requires_release_and_no_arrival_timer_fires_action() {
        let mut f = F::new();
        f.edge(10, 6);
        f.s.tick(f.host + Duration::from_millis(410));
        assert!(matches!(
            f.s.gesture.phase,
            Phase::Combo { fired: false, .. }
        ));
        f.s.tick(f.host + Duration::from_millis(10010));
        assert!(matches!(f.s.gesture.phase, Phase::Drain));
        assert!(f.send(true, 2, 10020, 0, 10020).is_empty());
    }
    #[test]
    fn millis_wrap_stale_snapshot_and_impossible_time_cancel() {
        let mut f = F::new();
        f.s = Stream::default();
        assert!(f.send(false, 0, u32::MAX - 50, 0, 0).is_empty());
        assert!(f.send(true, 1, u32::MAX - 40, 6, 10).is_empty());
        assert_eq!(f.send(true, 2, 358, 0, 409), vec![Action::Close]);
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f.send(false, 1, 9, 6, 100).is_empty());
        assert!(f.send(false, 1, 5000, 6, 101).is_empty());
        assert!(f.send(true, 2, 5010, 0, 110).is_empty());
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f.send(true, 2, 409, 0, 2000).is_empty());
    }
    #[test]
    fn canonical_raw_metadata_includes_full_u32_clock() {
        assert!(Evidence::parse("BUTTON_EDGE:1:4294967295:6").is_some());
        for bad in [
            "BUTTON_EDGE:0:1:0",
            "BUTTON_STATE:01:2:0",
            "BUTTON_EDGE:1:02:0",
            "BUTTON_STATE:0:2:16",
            "BUTTON_STATE:0:2:0:0",
            "BUTTON_STATE:0:4294967296:0",
        ] {
            assert!(Evidence::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn all_packet_orders_preserve_physical_combo_duration() {
        fn permutations(v: &mut [Evidence], at: usize, run: &mut impl FnMut(&[Evidence])) {
            if at == v.len() {
                run(v);
                return;
            }
            for i in at..v.len() {
                v.swap(at, i);
                permutations(v, at + 1, run);
                v.swap(at, i);
            }
        }
        for first in [2, 4] {
            for duration in [399, 400, 401] {
                let release = 110 + duration;
                let mut packets = [
                    Evidence {
                        edge: true,
                        water: 1,
                        time: 10,
                        mask: first,
                    },
                    Evidence {
                        edge: false,
                        water: 1,
                        time: 109,
                        mask: first,
                    },
                    Evidence {
                        edge: true,
                        water: 2,
                        time: 110,
                        mask: 6,
                    },
                    Evidence {
                        edge: false,
                        water: 2,
                        time: 500,
                        mask: 6,
                    },
                    Evidence {
                        edge: true,
                        water: 3,
                        time: release,
                        mask: 0,
                    },
                    Evidence {
                        edge: false,
                        water: 3,
                        time: release + 1,
                        mask: 0,
                    },
                ];
                permutations(&mut packets, 0, &mut |order| {
                    let mut f = F::new();
                    let mut actions = vec![];
                    for (i, &e) in order.iter().enumerate() {
                        actions.extend(f.s.input(
                            e,
                            f.host + Duration::from_millis(600 + i as u64),
                            true,
                        ));
                    }
                    assert_eq!(
                        actions,
                        vec![if duration < 400 {
                            Action::Close
                        } else {
                            Action::Hide
                        }],
                        "{order:?}"
                    );
                });
            }
        }
    }

    #[test]
    fn independent_streams_never_form_cross_device_combo_and_normal_latency_is_bounded() {
        let mut a = F::new();
        let mut b = F::new();
        a.edge(10, 2);
        b.edge(10, 4);
        assert_eq!(a.state(135, 2), vec![Action::Submit]);
        assert_eq!(b.edge(409, 0), vec![Action::Cycle]);
        for key in [2, 4, 6] {
            let mut f = F::new();
            f.edge(10, key);
            let mut fired = None;
            for t in (35..=510).step_by(25) {
                let actions = f.state(t, key);
                if !actions.is_empty() {
                    assert!(fired.is_none());
                    fired = Some(t - 10);
                }
            }
            let delay = fired.unwrap();
            assert!(if key == 2 {
                delay > 100 && delay <= 125
            } else {
                (400..=425).contains(&delay)
            });
        }
    }

    #[test]
    fn bounded_buffer_and_invalid_clock_require_fresh_session() {
        let mut f = F::new();
        for water in 2..=65 {
            assert!(f.send(true, water, water, 2, water.into()).is_empty());
        }
        assert!(f.send(true, 66, 66, 2, 66).is_empty());
        assert!(f.s.desynchronized);
        let mut f = F::new();
        f.edge(10, 6);
        assert!(f.send(true, 2, 9, 0, 20).is_empty());
        assert!(f.s.desynchronized);
        assert!(f.send(true, 3, 30, 2, 30).is_empty());
        assert!(f.send(true, 4, 40, 0, 40).is_empty());
    }

    #[test]
    fn multi_second_hold_and_device_watchdog_do_not_repeat_or_rearm_held_keys() {
        let mut f = F::new();
        f.edge(10, 6);
        let mut actions = vec![];
        for t in (35..=10010).step_by(25) {
            actions.extend(f.state(t, 6));
        }
        assert_eq!(actions, vec![Action::Hide]);
        assert!(matches!(f.s.gesture.phase, Phase::Drain));
        assert!(f.state(10035, 6).is_empty());
        assert!(f.edge(10040, 0).is_empty());
        f.edge(10050, 2);
        assert_eq!(f.edge(10060, 0), vec![Action::Submit]);

        // Device evidence can reach ten seconds before the receipt watchdog.
        let mut f = F::new();
        f.edge(10, 6);
        for t in (1000..=10000).step_by(1000) {
            f.send(false, 1, t, 6, u64::from(t - 500));
        }
        let generation = f.s.generation;
        assert!(f.send(false, 1, 10010, 6, 9510).is_empty());
        assert_ne!(f.s.generation, generation);
        assert!(!f.s.desynchronized);
        assert!(matches!(f.s.gesture.phase, Phase::Drain));
    }

    #[test]
    fn triple_orders_and_inclusive_boundaries_toggle_once_after_release() {
        const ORDERS: [[u8; 3]; 6] = [
            [1, 2, 4],
            [1, 4, 2],
            [2, 1, 4],
            [2, 4, 1],
            [4, 1, 2],
            [4, 2, 1],
        ];
        fn mask(keys: u8) -> u8 {
            keys | (u8::from(keys & 1 != 0) << 3)
        }
        for gap in [0, 99, 100, 101] {
            for order in ORDERS {
                for release in ORDERS {
                    let mut f = F::new();
                    let mut keys = 0;
                    for (i, key) in order.into_iter().enumerate() {
                        keys |= key;
                        assert!(f
                            .edge(20 + if i == 2 { gap } else { 0 }, mask(keys))
                            .is_empty());
                    }
                    for time in (150..=4000).step_by(25) {
                        assert!(f.state(time, 15).is_empty());
                    }
                    let released = keys ^ release[0];
                    assert!(f.edge(4010, mask(released)).is_empty());
                    assert!(f.edge(4020, 15).is_empty());
                    for (i, key) in release.into_iter().enumerate() {
                        keys ^= key;
                        let expected = if i == 2 && gap <= 100 {
                            vec![Action::ToggleProvider]
                        } else {
                            vec![]
                        };
                        assert_eq!(f.edge(4030 + i as u32, mask(keys)), expected);
                    }
                    assert!(f.state(4050, 0).is_empty());
                }
            }
        }
    }

    #[test]
    fn triple_atomic_inhibit_before_debounce_and_reordered_release() {
        let mut f = F::new();
        assert!(f.edge(10, 8).is_empty());
        for time in [50, 100, 150] {
            assert!(f.state(time, 8).is_empty());
        }
        assert!(f.send(true, 3, 200, 0, 210).is_empty());
        assert!(f.send(false, 3, 225, 0, 225).is_empty());
        assert_eq!(f.send(true, 2, 175, 15, 240), vec![Action::ToggleProvider]);
        assert!(f.send(true, 3, 200, 0, 250).is_empty());
    }

    #[test]
    fn reordered_edge_received_without_permission_does_not_replay_on_recovery() {
        let mut f = F::new();
        assert!(f
            .s
            .input(
                Evidence {
                    edge: true,
                    water: 2,
                    time: 20,
                    mask: 15
                },
                f.host + Duration::from_millis(20),
                false
            )
            .is_empty());
        assert!(f.send(true, 1, 10, 8, 21).is_empty());
        assert!(f.send(true, 3, 30, 0, 30).is_empty());
        assert!(f.send(true, 4, 40, 15, 40).is_empty());
        assert_eq!(f.send(true, 5, 50, 0, 50), vec![Action::ToggleProvider]);
    }

    #[test]
    fn triple_cancellation_and_non_overlapping_keys_drain_safely() {
        let mut f = F::new();
        f.edge(10, 15);
        f.s.cancel();
        assert!(f.edge(20, 11).is_empty());
        assert!(f.edge(21, 15).is_empty());
        assert!(f.edge(22, 0).is_empty());
        assert!(f.edge(30, 2).is_empty());
        assert!(f.edge(40, 10).is_empty()); // raw PTT, but its debounced bit is clear
        assert!(f.edge(50, 13).is_empty()); // PTT + Switch after Submit was released
        assert!(f.edge(60, 0).is_empty());
        assert!(f.edge(70, 15).is_empty());
        assert_eq!(f.edge(80, 0), vec![Action::ToggleProvider]);
    }
}
