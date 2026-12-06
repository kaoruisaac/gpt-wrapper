//! Authenticated X1 snapshots. Transport authenticates before calling this module.
use std::time::{Duration, Instant};
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub seq: u32,
    pub action: String,
    pub ptt: bool,
    pub submit: bool,
    pub mode: String,
    pub press: u32,
    pub segment: u32,
    pub combo: u32,
    pub suppress: bool,
}
pub fn number(s: &str) -> Option<u32> {
    let n = s.parse::<u32>().ok()?;
    (n < 0xffff_fff0 && n.to_string() == s).then_some(n)
}
fn bit(s: &str) -> Option<bool> {
    match s {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabEvent {
    pub kind: Kind,
    pub gesture: u32,
    pub elapsed: u32,
}

impl Frame {
    pub fn parse(f: &[&str]) -> Option<Self> {
        if f.len() != 14 || f[0] != "X1" || f[1] != "E" {
            return None;
        }
        let s = Self {
            seq: number(f[5])?,
            action: f[6].into(),
            ptt: bit(f[7])?,
            submit: bit(f[8])?,
            mode: f[9].into(),
            press: number(f[10])?,
            segment: number(f[11])?,
            combo: number(f[12])?,
            suppress: bit(f[13])?,
        };
        if s.seq == 0 || s.press > s.segment || s.segment > s.seq || s.combo > s.seq {
            return None;
        }
        let state = match s.mode.as_str() {
            "IDLE" => !s.ptt,
            "TALK" => s.ptt && !s.submit && s.press > 0 && s.segment > 0,
            "COMBO" => s.ptt && s.submit && s.combo > 0 && s.suppress,
            "FINISH_NO_SEND" => !s.ptt && s.suppress && s.combo > 0,
            "RESETTING" => s.suppress,
            _ => false,
        };
        if !state
            || (s.combo > 0 && !s.suppress)
            || (s.suppress && s.combo == 0 && s.action != "RESET")
        {
            return None;
        }
        let action = match s.action.as_str() {
            "DOWN" => {
                s.mode == "TALK"
                    && s.press == s.seq
                    && s.segment == s.seq
                    && s.combo == 0
                    && !s.suppress
            }
            "UP" => !s.ptt && s.press > 0 && matches!(s.mode.as_str(), "IDLE" | "FINISH_NO_SEND"),
            "SUBMIT" | "SUBMIT_PRESS" => s.mode == "IDLE" && s.submit && !s.suppress,
            "SUBMIT_TAP" => s.mode == "IDLE" && !s.ptt && !s.submit && !s.suppress,
            "SWITCH_RELEASE" => !s.ptt && matches!(s.mode.as_str(), "IDLE" | "FINISH_NO_SEND"),
            "SWITCH_DOWN" | "SWITCH_UP" | "SWITCH_TAB" => s.switch_tab_state(),
            "SWITCH_CANCEL" => true,
            "COMBO_BEGIN" => s.mode == "COMBO" && s.combo == s.seq,
            "COMBO_RESUME" => s.mode == "TALK" && s.combo > 0 && s.segment == s.seq && s.suppress,
            "COMBO_END" => s.mode == "FINISH_NO_SEND",
            "RESET" => s.mode == "RESETTING",
            "STATE" => true,
            _ => {
                s.raw_event()
                    .is_some_and(|e| (e.mask & 2 != 0) == s.submit && (!s.ptt || e.mask & 1 != 0))
                    || s.tab_event().is_some_and(|e| {
                        e.kind == Kind::TabCancel
                            || (!s.ptt
                                && matches!(s.mode.as_str(), "IDLE" | "FINISH_NO_SEND")
                                && (!matches!(e.kind, Kind::TabDown | Kind::TabHold) || s.submit))
                    })
            }
        };
        action.then_some(s)
    }
    // Metadata stays inside the signed X1 action field; old Hosts reject the
    // unknown action rather than translating it to Submit/Switch.
    pub fn tab_event(&self) -> Option<TabEvent> {
        let mut parts = self.action.split(':');
        let kind = match parts.next()? {
            "TAB_DOWN" => Kind::TabDown,
            "TAB_UP" => Kind::TabUp,
            "TAB_CANCEL" => Kind::TabCancel,
            "TAB_HOLD" => Kind::TabHold,
            _ => return None,
        };
        let gesture = number(parts.next()?)?;
        let elapsed = number(parts.next()?)?;
        if parts.next().is_some()
            || gesture == 0
            || elapsed > 10000
            || (kind == Kind::TabDown && (gesture != self.seq || elapsed != 0))
            || (kind != Kind::TabDown && gesture >= self.seq)
        {
            return None;
        }
        Some(TabEvent {
            kind,
            gesture,
            elapsed,
        })
    }
    pub fn raw_event(&self) -> Option<crate::raw_buttons::Evidence> {
        crate::raw_buttons::Evidence::parse(&self.action)
    }
    pub fn tab_transport(&self) -> bool {
        self.raw_event().is_some()
            || self.tab_event().is_some()
            || matches!(
                self.action.as_str(),
                "SWITCH_DOWN" | "SWITCH_UP" | "SWITCH_RELEASE" | "SWITCH_CANCEL" | "SWITCH_TAB"
            )
    }
    fn switch_tab_state(&self) -> bool {
        !self.ptt
            && !self.submit
            && matches!(self.mode.as_str(), "IDLE" | "FINISH_NO_SEND")
            && self.segment < self.seq
            && self.combo < self.seq
    }
    pub fn idle_management(&self) -> bool {
        self.action == "STATE"
            && self.mode == "IDLE"
            && !self.ptt
            && !self.submit
            && self.press == 0
            && self.segment == 0
            && self.combo == 0
            && !self.suppress
    }
}
#[derive(Default)]
pub struct Replay {
    high: Option<u64>,
    bits: u128,
}
impl Replay {
    pub fn accept(&mut self, seq: u64) -> bool {
        let Some(high) = self.high else {
            self.high = Some(seq);
            self.bits = 1;
            return true;
        };
        if seq > high {
            let d = seq - high;
            self.bits = if d >= 128 { 1 } else { (self.bits << d) | 1 };
            self.high = Some(seq);
            return true;
        }
        let d = high - seq;
        if d >= 128 || self.bits & (1u128 << d) != 0 {
            return false;
        }
        self.bits |= 1u128 << d;
        true
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Down,
    Up,
    Submit,
    SwitchDown,
    SwitchUp,
    SwitchCancel,
    SwitchLegacy,
    TabDown,
    TabUp,
    TabCancel,
    TabHold,
    Pause,
    Resume,
    FinishNoSend,
    Cancel,
}
#[derive(Default)]
pub struct Controls {
    pub replay: Replay,
    pub latest: Option<Frame>,
    pub armed: bool,
    pub active: u32,
    pub barrier: u32,
    pub consumed_press: u32,
    pub switch_down_seq: Option<u32>,
    tab_active: Option<(u32, u32)>,
    tab_started: Option<Instant>,
    raw_buttons: bool,
}
impl Controls {
    pub fn select_raw_buttons(&mut self) {
        self.raw_buttons = true;
        self.switch_down_seq = None;
        self.tab_active = None;
        self.tab_started = None;
    }
    pub fn expire_tab(&mut self, now: Instant) -> bool {
        if self
            .tab_started
            .is_some_and(|start| now.saturating_duration_since(start) >= Duration::from_secs(10))
        {
            self.tab_started = None;
            return self.tab_active.take().is_some();
        }
        false
    }

    // Only a strictly newer snapshot can alter PTT. Submit has a separate replay
    // window, but cannot cross a later press/Combo/cancellation boundary.
    pub fn apply(&mut self, f: &Frame, dictation: bool, submit: bool) -> Vec<Kind> {
        // Raw evidence belongs exclusively to the per-peer Host arbitrator.
        // It must never change PTT snapshots, armed state or the audio lease.
        if f.raw_event().is_some() {
            return vec![];
        }
        let seq = u64::from(f.seq);
        let newer = self.replay.high.is_none_or(|high| seq > high);
        if !self.replay.accept(seq) {
            return vec![];
        }
        if let Some(event) = f.tab_event() {
            if event.kind == Kind::TabDown {
                let busy = self.active != 0
                    || self.tab_active.is_some()
                    || self.latest.as_ref().is_some_and(|s| {
                        s.ptt || matches!(s.mode.as_str(), "TALK" | "COMBO" | "RESETTING")
                    });
                if !newer || !submit || !self.armed || busy {
                    return vec![];
                }
                self.tab_active = Some((event.gesture, 0));
                self.tab_started = Some(Instant::now());
                self.armed = false;
                self.barrier = self.barrier.max(f.seq);
                let mut out = vec![];
                if self.switch_down_seq.take().is_some() {
                    out.push(Kind::SwitchCancel);
                }
                out.push(Kind::TabDown);
                return out;
            }
            let Some((gesture, elapsed)) = self.tab_active else {
                return vec![];
            };
            if gesture != event.gesture {
                return vec![];
            }
            if event.kind == Kind::TabCancel || !submit || f.ptt || event.elapsed < elapsed {
                self.tab_active = None;
                self.tab_started = None;
                return vec![Kind::TabCancel];
            }
            if event.kind == Kind::TabUp {
                self.tab_active = None;
                self.tab_started = None;
            } else {
                self.tab_active = Some((gesture, event.elapsed));
            }
            return vec![event.kind];
        }
        let mut tab_cancel = vec![];
        if newer
            && (f.ptt || matches!(f.mode.as_str(), "TALK" | "COMBO" | "RESETTING"))
            && self.tab_active.take().is_some()
        {
            self.tab_started = None;
            tab_cancel.push(Kind::TabCancel);
        }
        // Switch edges are separate from PTT snapshots. A late UP after a newer
        // heartbeat may still close its matching DOWN, but cannot start a gesture.
        match f.action.as_str() {
            "SWITCH_TAB" => {
                let busy = self.active != 0
                    || self.switch_down_seq.is_some()
                    || self
                        .latest
                        .as_ref()
                        .is_some_and(|s| s.ptt || s.submit || s.mode == "RESETTING");
                return if newer && submit && !busy && f.switch_tab_state() {
                    vec![Kind::SwitchLegacy]
                } else {
                    vec![]
                };
            }
            "SWITCH_DOWN" => {
                let busy = self.active != 0
                    || self
                        .latest
                        .as_ref()
                        .is_some_and(|s| s.ptt || s.submit || s.mode == "RESETTING");
                if newer
                    && submit
                    && !busy
                    && self.switch_down_seq.is_none()
                    && self.tab_active.is_none()
                    && f.switch_tab_state()
                {
                    self.switch_down_seq = Some(f.seq);
                    return vec![Kind::SwitchDown];
                }
                return vec![];
            }
            "SWITCH_UP" | "SWITCH_RELEASE" | "SWITCH_CANCEL" => {
                let Some(down) = self.switch_down_seq else {
                    return vec![];
                };
                if f.seq <= down {
                    return vec![];
                }
                self.switch_down_seq = None;
                if submit
                    && ((f.action == "SWITCH_UP" && f.switch_tab_state())
                        || (f.action == "SWITCH_RELEASE" && !f.ptt))
                {
                    return vec![Kind::SwitchUp];
                }
                return vec![Kind::SwitchCancel];
            }
            _ => {}
        }
        let mut switch_cancel = tab_cancel;
        if newer
            && self.switch_down_seq.is_some()
            && (f.ptt || f.submit || matches!(f.mode.as_str(), "COMBO" | "RESETTING" | "TALK"))
        {
            self.switch_down_seq = None;
            switch_cancel.push(Kind::SwitchCancel);
        }
        if matches!(f.action.as_str(), "SUBMIT" | "SUBMIT_PRESS" | "SUBMIT_TAP") {
            let allowed = submit
                && self.armed
                && self.active == 0
                && self.tab_active.is_none()
                && f.seq > self.barrier
                && self.latest.as_ref().is_none_or(|s| {
                    !s.ptt && s.press == f.press && (f.action != "SUBMIT" || !s.submit)
                });
            self.barrier = self.barrier.max(f.seq);
            if allowed {
                if f.action != "SUBMIT" {
                    self.armed = !f.submit
                        || self
                            .latest
                            .as_ref()
                            .is_some_and(|s| s.seq > f.seq && !s.submit);
                }
                switch_cancel.push(Kind::Submit);
            }
            return switch_cancel;
        }
        if self.latest.as_ref().is_some_and(|s| f.seq <= s.seq) {
            return switch_cancel;
        }
        if self
            .latest
            .as_ref()
            .is_some_and(|s| s.press == f.press && s.suppress && !f.suppress)
        {
            return vec![];
        }
        let mut out = switch_cancel;
        let previous = self.latest.replace(f.clone());
        let previous_barrier = self.barrier;
        if f.suppress {
            self.barrier = self.barrier.max(f.combo);
        }
        if !f.ptt && !f.submit {
            self.armed = true;
        }
        if self.active != 0 && f.press != self.active {
            out.push(Kind::Cancel);
            self.active = 0;
        }
        if f.mode == "RESETTING" {
            self.barrier = f.seq;
            self.armed = false;
            if self.active != 0 {
                out.push(Kind::Cancel);
                self.active = 0;
            }
        } else if !f.ptt {
            self.consumed_press = self.consumed_press.max(f.press);
            if self.active != 0 {
                out.push(if f.suppress {
                    Kind::FinishNoSend
                } else {
                    Kind::Up
                });
                self.active = 0;
            }
        } else if self.raw_buttons
            && self.active == 0
            && f.combo > 0
            && f.press > self.consumed_press
            && f.press > previous_barrier
            && matches!(f.mode.as_str(), "COMBO" | "TALK")
        {
            // The raw stream still has to authorize this press before UI/audio
            // can start. The authenticated combo can repair a lost early DOWN.
            self.consumed_press = f.press;
            if self.armed && dictation {
                self.active = f.press;
                self.armed = false;
                out.push(Kind::Down);
            }
        } else if f.mode == "COMBO" {
            if self.active != 0 {
                out.push(Kind::Pause);
            }
        } else if f.mode == "TALK" && f.combo > 0 {
            if self.active == f.press
                && self.active != 0
                && previous
                    .as_ref()
                    .is_some_and(|p| p.segment != f.segment || p.mode == "COMBO")
            {
                out.push(Kind::Resume);
            }
        } else if f.mode == "TALK" && f.press > self.consumed_press {
            self.consumed_press = f.press;
            if self.armed && dictation && f.seq > self.barrier {
                self.active = f.press;
                self.armed = false;
                out.push(Kind::Down);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(
        seq: u32,
        action: &str,
        p: bool,
        s: bool,
        mode: &str,
        press: u32,
        segment: u32,
        combo: u32,
        suppress: bool,
    ) -> Frame {
        Frame {
            seq,
            action: action.into(),
            ptt: p,
            submit: s,
            mode: mode.into(),
            press,
            segment,
            combo,
            suppress,
        }
    }
    #[test]
    fn replay_window_never_reopens_evicted_sequences() {
        let mut r = Replay::default();
        assert!(r.accept(500));
        assert!(r.accept(400));
        assert!(!r.accept(400));
        assert!(!r.accept(372));
        assert!(r.accept(1000));
        assert!(!r.accept(500));
    }
    #[test]
    fn combo_repairs_pause_without_restarting_or_allowing_send() {
        let mut c = Controls::default();
        c.apply(
            &frame(1, "STATE", false, false, "IDLE", 0, 0, 0, false),
            true,
            true,
        );
        assert_eq!(
            c.apply(
                &frame(2, "DOWN", true, false, "TALK", 2, 2, 0, false),
                true,
                true
            ),
            vec![Kind::Down]
        );
        assert_eq!(
            c.apply(
                &frame(5, "STATE", true, false, "TALK", 2, 4, 3, true),
                true,
                true
            ),
            vec![Kind::Resume]
        );
        assert!(c
            .apply(
                &frame(3, "COMBO_BEGIN", true, true, "COMBO", 2, 2, 3, true),
                true,
                true
            )
            .is_empty());
        assert_eq!(
            c.apply(
                &frame(6, "STATE", false, false, "FINISH_NO_SEND", 2, 4, 3, true),
                true,
                true
            ),
            vec![Kind::FinishNoSend]
        );
        assert!(c
            .apply(
                &frame(7, "STATE", true, false, "TALK", 2, 4, 3, true),
                true,
                true
            )
            .is_empty());
    }
    #[test]
    fn unavailable_press_cannot_start_when_audio_recovers_and_submit_is_independent() {
        let mut c = Controls::default();
        c.apply(
            &frame(1, "STATE", false, false, "IDLE", 0, 0, 0, false),
            false,
            true,
        );
        assert_eq!(
            c.apply(
                &frame(2, "SUBMIT", false, true, "IDLE", 0, 0, 0, false),
                false,
                true
            ),
            vec![Kind::Submit]
        );
        assert!(c
            .apply(
                &frame(3, "DOWN", true, false, "TALK", 3, 3, 0, false),
                false,
                true
            )
            .is_empty());
        assert!(c
            .apply(
                &frame(4, "STATE", true, false, "TALK", 3, 3, 0, false),
                true,
                true
            )
            .is_empty());
    }
    #[test]
    fn reconnect_held_and_orphan_resume_never_start() {
        let mut c = Controls::default();
        assert!(c
            .apply(
                &frame(2, "DOWN", true, false, "TALK", 2, 2, 0, false),
                true,
                true
            )
            .is_empty());
        c.apply(
            &frame(3, "STATE", false, false, "IDLE", 2, 2, 0, false),
            true,
            true,
        );
        assert!(c
            .apply(
                &frame(6, "COMBO_RESUME", true, false, "TALK", 4, 6, 5, true),
                true,
                true
            )
            .is_empty());
    }
    #[test]
    fn terminal_combo_allows_only_a_new_independent_submit_and_never_late_down() {
        let mut c = Controls::default();
        c.apply(
            &frame(1, "STATE", false, false, "IDLE", 0, 0, 0, false),
            true,
            true,
        );
        c.apply(
            &frame(2, "DOWN", true, false, "TALK", 2, 2, 0, false),
            true,
            true,
        );
        c.apply(
            &frame(3, "COMBO_BEGIN", true, true, "COMBO", 2, 2, 3, true),
            true,
            true,
        );
        assert_eq!(
            c.apply(
                &frame(
                    4,
                    "COMBO_END",
                    false,
                    false,
                    "FINISH_NO_SEND",
                    2,
                    2,
                    3,
                    true
                ),
                true,
                true
            ),
            vec![Kind::FinishNoSend]
        );
        assert_eq!(
            c.apply(
                &frame(5, "SUBMIT", false, true, "IDLE", 2, 2, 0, false),
                false,
                true
            ),
            vec![Kind::Submit]
        );
        assert!(c
            .apply(
                &frame(5, "SUBMIT", false, true, "IDLE", 2, 2, 0, false),
                false,
                true
            )
            .is_empty());
        assert!(c
            .apply(
                &frame(6, "STATE", true, false, "TALK", 2, 2, 0, false),
                true,
                true
            )
            .is_empty());
    }
    #[test]
    fn parser_rejects_noncanonical_and_illegal_combo_fields() {
        let f = [
            "X1",
            "E",
            "AABBCCDDEEFF",
            "dn",
            "hn",
            "2",
            "DOWN",
            "1",
            "0",
            "TALK",
            "2",
            "2",
            "0",
            "0",
        ];
        assert!(Frame::parse(&f).is_some());
        let mut bad = f;
        bad[5] = "02";
        assert!(Frame::parse(&bad).is_none());
        let mut bad = f;
        bad[12] = "3";
        assert!(Frame::parse(&bad).is_none());
        let mut bad = f;
        bad[13] = "1";
        assert!(Frame::parse(&bad).is_none());
        let mut bad = f;
        bad[8] = "1";
        assert!(Frame::parse(&bad).is_none());
    }

    #[test]
    fn switch_edges_require_idle_snapshot_except_cancel() {
        let idle = [
            "X1",
            "E",
            "device",
            "dn",
            "hn",
            "8",
            "SWITCH_DOWN",
            "0",
            "0",
            "IDLE",
            "0",
            "0",
            "0",
            "0",
        ];
        assert!(Frame::parse(&idle).is_some());
        for (index, value) in [
            (7, "1"),
            (8, "1"),
            (9, "TALK"),
            (10, "1"),
            (12, "1"),
            (13, "1"),
        ] {
            let mut bad = idle;
            bad[index] = value;
            assert!(Frame::parse(&bad).is_none());
        }
        let mut up = idle;
        up[6] = "SWITCH_UP";
        assert!(Frame::parse(&up).is_some());
        let mut cancel = idle;
        cancel[6] = "SWITCH_CANCEL";
        cancel[9..].copy_from_slice(&["TALK", "2", "2", "0", "0"]);
        cancel[7] = "1";
        assert!(Frame::parse(&cancel).is_some());
    }
    #[test]
    fn down_up_replay_and_old_edges_do_not_retrigger() {
        let mut c = Controls::default();
        let down = frame(2, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false);
        let up = frame(4, "SWITCH_UP", false, false, "IDLE", 0, 0, 0, false);
        assert_eq!(c.apply(&down, false, true), vec![Kind::SwitchDown]);
        assert!(c.apply(&down, false, true).is_empty());
        // A periodic heartbeat may be newer than a delayed release.
        assert!(c
            .apply(
                &frame(5, "STATE", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
        assert_eq!(c.apply(&up, false, true), vec![Kind::SwitchUp]);
        assert!(c.apply(&up, false, true).is_empty());
        assert!(c.switch_down_seq.is_none());
        // An older new gesture never starts after the heartbeat.
        assert!(c
            .apply(
                &frame(3, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
        assert_eq!(
            c.apply(
                &frame(6, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchDown]
        );
        assert_eq!(
            c.apply(
                &frame(7, "SWITCH_CANCEL", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchCancel]
        );
        assert!(c
            .apply(
                &frame(8, "SWITCH_UP", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
    }
    #[test]
    fn ptt_or_submit_interrupts_switch_without_affecting_their_events() {
        let mut c = Controls::default();
        c.apply(
            &frame(1, "STATE", false, false, "IDLE", 0, 0, 0, false),
            true,
            true,
        );
        assert_eq!(
            c.apply(
                &frame(2, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchDown]
        );
        assert_eq!(
            c.apply(
                &frame(3, "DOWN", true, false, "TALK", 3, 3, 0, false),
                true,
                true
            ),
            vec![Kind::SwitchCancel, Kind::Down]
        );
        assert!(c.switch_down_seq.is_none());
        assert!(c
            .apply(
                &frame(4, "SWITCH_UP", false, false, "IDLE", 3, 3, 0, false),
                true,
                true
            )
            .is_empty());
        assert_eq!(
            c.apply(
                &frame(5, "UP", false, false, "IDLE", 3, 3, 0, false),
                true,
                true
            ),
            vec![Kind::Up]
        );
        assert_eq!(
            c.apply(
                &frame(6, "SWITCH_DOWN", false, false, "IDLE", 3, 3, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchDown]
        );
        assert_eq!(
            c.apply(
                &frame(7, "SUBMIT", false, true, "IDLE", 3, 3, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchCancel, Kind::Submit]
        );
        assert!(c.switch_down_seq.is_none());
    }
    #[test]
    fn previous_v2_single_switch_packet_remains_a_short_press() {
        let mut c = Controls::default();
        let legacy = frame(2, "SWITCH_TAB", false, false, "IDLE", 0, 0, 0, false);
        assert_eq!(c.apply(&legacy, false, true), vec![Kind::SwitchLegacy]);
        assert!(c.apply(&legacy, false, true).is_empty());
        assert!(c.switch_down_seq.is_none());
        let down = frame(3, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false);
        assert_eq!(c.apply(&down, false, true), vec![Kind::SwitchDown]);
        assert!(c
            .apply(
                &frame(4, "SWITCH_TAB", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
    }
    #[test]
    fn orphan_up_and_forbidden_start_cannot_open_gesture() {
        let mut c = Controls::default();
        assert!(c
            .apply(
                &frame(3, "SWITCH_UP", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
        assert!(c
            .apply(
                &frame(2, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
        assert!(c
            .apply(
                &frame(4, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                false
            )
            .is_empty());
        assert!(c
            .apply(
                &frame(5, "SWITCH_UP", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            )
            .is_empty());
        assert_eq!(
            c.apply(
                &frame(6, "SWITCH_DOWN", false, false, "IDLE", 0, 0, 0, false),
                false,
                true
            ),
            vec![Kind::SwitchDown]
        );
        assert_eq!(
            c.apply(
                &frame(7, "SWITCH_UP", false, false, "IDLE", 0, 0, 0, false),
                false,
                false
            ),
            vec![Kind::SwitchCancel]
        );
    }
    fn idle(seq: u32) -> Frame {
        frame(seq, "STATE", false, false, "IDLE", 0, 0, 0, false)
    }
    fn tab(seq: u32, code: &str, id: u32, elapsed: u32) -> Frame {
        let mut f = idle(seq);
        f.action = format!("{code}:{id}:{elapsed}");
        f.submit = code == "TAB_DOWN" || code == "TAB_HOLD";
        f
    }
    #[test]
    fn combo_identity_replay_reordering_and_switch_cancellation() {
        let mut c = Controls::default();
        c.apply(&idle(1), false, true);
        let mut single = idle(2);
        single.action = "SWITCH_DOWN".into();
        assert_eq!(c.apply(&single, false, true), vec![Kind::SwitchDown]);
        let down = tab(3, "TAB_DOWN", 3, 0);
        assert_eq!(
            c.apply(&down, false, true),
            vec![Kind::SwitchCancel, Kind::TabDown]
        );
        assert!(c.apply(&down, false, true).is_empty());
        // A STATE cannot create an action and does not change the active identity.
        assert!(c.apply(&idle(7), false, true).is_empty());
        assert_eq!(
            c.apply(&tab(5, "TAB_HOLD", 3, 390), false, true),
            vec![Kind::TabHold]
        );
        assert!(c.apply(&tab(6, "TAB_UP", 2, 399), false, true).is_empty());
        assert_eq!(
            c.apply(&tab(4, "TAB_UP", 3, 399), false, true),
            vec![Kind::TabUp]
        );
        assert!(c.apply(&tab(4, "TAB_UP", 3, 399), false, true).is_empty());
        assert!(c.apply(&tab(8, "TAB_HOLD", 3, 450), false, true).is_empty());
        assert_eq!(c.latest.as_ref().unwrap().seq, 7); // no PTT state/lease update
        assert!(c.apply(&tab(6, "TAB_DOWN", 6, 0), false, true).is_empty());
    }
    #[test]
    fn combo_cancel_permission_ptt_reset_and_orphan_edges_never_restart() {
        let mut c = Controls::default();
        assert!(c.apply(&tab(1, "TAB_DOWN", 1, 0), false, true).is_empty());
        c.apply(&idle(2), false, true);
        assert!(c.apply(&tab(3, "TAB_DOWN", 3, 0), false, false).is_empty());
        assert!(c.apply(&tab(4, "TAB_UP", 3, 399), false, true).is_empty());
        assert_eq!(
            c.apply(&tab(5, "TAB_DOWN", 5, 0), false, true),
            vec![Kind::TabDown]
        );
        assert_eq!(
            c.apply(&tab(6, "TAB_HOLD", 5, 400), false, false),
            vec![Kind::TabCancel]
        );
        assert!(c.apply(&tab(7, "TAB_UP", 5, 500), false, true).is_empty());
        c.apply(&idle(8), false, true);
        assert_eq!(
            c.apply(&tab(9, "TAB_DOWN", 9, 0), true, true),
            vec![Kind::TabDown]
        );
        let ptt = frame(10, "DOWN", true, false, "TALK", 10, 10, 0, false);
        assert!(c.apply(&ptt, true, true).contains(&Kind::TabCancel));
        assert!(c.apply(&tab(11, "TAB_UP", 9, 399), true, true).is_empty());
        let mut reset = idle(12);
        reset.action = "RESET".into();
        reset.mode = "RESETTING".into();
        reset.suppress = true;
        reset.combo = 12;
        c.apply(&reset, true, true);
        assert!(c.apply(&tab(13, "TAB_DOWN", 13, 0), true, true).is_empty());
    }
    #[test]
    fn signed_combo_metadata_is_canonical_and_cannot_be_tampered() {
        use super::super::wire::{sign, verified};
        let base =
            "X1|E|AABBCCDDEEFF|0011223344556677|8899aabbccddeeff|2|TAB_DOWN:2:0|0|1|IDLE|0|0|0|0";
        let key = [7; 32];
        let packet = sign(&key, base);
        let fields = verified(&key, &packet).unwrap();
        assert!(Frame::parse(&fields).is_some());
        assert!(verified(&key, &packet.replace("TAB_DOWN:2:0", "TAB_DOWN:3:0")).is_none());
        for action in [
            "TAB_DOWN:02:0",
            "TAB_DOWN:1:0",
            "TAB_DOWN:2:1",
            "TAB_UP:2:399",
            "TAB_UP:1:10001",
            "TAB_HOLD:1:0400",
            "TAB_UP:1:399:0",
        ] {
            let changed = sign(&key, &base.replace("TAB_DOWN:2:0", action));
            assert!(
                Frame::parse(&verified(&key, &changed).unwrap()).is_none(),
                "{action}"
            );
        }
        // Management mode permits STATE only, never timed tab actions.
        assert!(!Frame::parse(&fields).unwrap().idle_management());
    }
    #[test]
    fn pending_submit_accepts_true_held_snapshot_and_short_tap_release() {
        let mut c = Controls::default();
        c.apply(&idle(1), false, true);
        let mut held = idle(2);
        held.submit = true;
        c.apply(&held, false, true);
        let mut submit = held.clone();
        submit.seq = 3;
        submit.action = "SUBMIT_PRESS".into();
        assert_eq!(c.apply(&submit, false, true), vec![Kind::Submit]);
        submit.seq = 4;
        assert!(c.apply(&submit, false, true).is_empty());
        c.apply(&idle(5), false, true);
        let mut tap = idle(6);
        tap.action = "SUBMIT_TAP".into();
        assert_eq!(c.apply(&tap, false, true), vec![Kind::Submit]);
        assert!(c.apply(&tap, false, true).is_empty());
        tap.seq = 7;
        assert_eq!(c.apply(&tap, false, true), vec![Kind::Submit]);
        // An earlier delayed Submit cannot cross the new combo's barrier.
        assert_eq!(
            c.apply(&tab(9, "TAB_DOWN", 9, 0), false, true),
            vec![Kind::TabDown]
        );
        submit.seq = 8;
        assert!(c.apply(&submit, false, true).is_empty());
    }
    #[test]
    fn missing_combo_release_expires_and_allows_a_fresh_released_press() {
        let mut c = Controls::default();
        c.apply(&idle(1), false, true);
        c.apply(&tab(2, "TAB_DOWN", 2, 0), false, true);
        let start = c.tab_started.unwrap();
        assert!(!c.expire_tab(start + Duration::from_millis(9999)));
        assert!(c.expire_tab(start + Duration::from_secs(10)));
        assert!(!c.expire_tab(start + Duration::from_secs(11)));
        assert!(c.apply(&tab(3, "TAB_UP", 2, 399), false, true).is_empty());
        // No released STATE yet: the watchdog alone must not rearm destructive input.
        assert!(c.apply(&tab(4, "TAB_DOWN", 4, 0), false, true).is_empty());
        c.apply(&idle(5), false, true);
        assert_eq!(
            c.apply(&tab(6, "TAB_DOWN", 6, 0), false, true),
            vec![Kind::TabDown]
        );
    }

    #[test]
    fn old_firmware_rapid_independent_submits_do_not_require_new_release_frames() {
        let mut c = Controls::default();
        c.apply(&idle(1), false, true);
        for seq in 2..6 {
            let mut old = idle(seq);
            old.action = "SUBMIT".into();
            old.submit = true;
            assert_eq!(c.apply(&old, false, true), vec![Kind::Submit]);
            assert!(c.apply(&old, false, true).is_empty());
        }
    }

    #[test]
    fn combo_up_accepts_either_release_order_but_hold_requires_submit_still_down() {
        let mut fields = [
            "X1",
            "E",
            "device",
            "dn",
            "hn",
            "3",
            "TAB_UP:2:399",
            "0",
            "0",
            "IDLE",
            "0",
            "0",
            "0",
            "0",
        ];
        assert!(Frame::parse(&fields).is_some());
        fields[8] = "1";
        assert!(Frame::parse(&fields).is_some());
        fields[6] = "TAB_HOLD:2:400";
        assert!(Frame::parse(&fields).is_some());
        fields[8] = "0";
        assert!(Frame::parse(&fields).is_none());
    }
    #[test]
    fn signed_raw_evidence_cannot_tamper_state_or_touch_ptt_lease() {
        use super::super::wire::{sign, verified};
        let key = [42; 32];
        let base = "X1|E|AABBCCDDEEFF|0011223344556677|8899aabbccddeeff|9|BUTTON_EDGE:1:4294967295:6|0|1|IDLE|0|0|0|0";
        let packet = sign(&key, base);
        let raw = Frame::parse(&verified(&key, &packet).unwrap()).unwrap();
        assert!(raw.tab_transport());
        assert!(!raw.idle_management());
        assert!(verified(&key, &packet.replace(":6|", ":0|")).is_none());
        let mut c = Controls::default();
        c.apply(&idle(1), true, true);
        assert!(c.apply(&raw, true, true).is_empty());
        assert_eq!(c.latest.as_ref().unwrap().seq, 1);
        assert_eq!(c.active, 0);
        assert!(c.armed);
        let bad = sign(&key, &base.replace(":6|", ":4|"));
        assert!(Frame::parse(&verified(&key, &bad).unwrap()).is_none());
        for bad in [
            "BUTTON_EDGE:0:1:6",
            "BUTTON_EDGE:1:1:16",
            "BUTTON_EDGE:01:1:6",
        ] {
            let packet = sign(&key, &base.replace("BUTTON_EDGE:1:4294967295:6", bad));
            assert!(Frame::parse(&verified(&key, &packet).unwrap()).is_none());
        }
    }
    #[test]
    fn raw_negotiation_preserves_active_ptt_and_replay() {
        let mut c = Controls::default();
        c.apply(&idle(1), true, true);
        c.apply(
            &frame(2, "DOWN", true, false, "TALK", 2, 2, 0, false),
            true,
            true,
        );
        assert_eq!(c.active, 2);
        let snapshot = c.latest.clone();
        c.select_raw_buttons();
        assert_eq!(c.active, 2);
        assert_eq!(c.latest, snapshot);
        assert!(!c.replay.accept(2));
        assert_eq!(
            c.apply(
                &frame(3, "UP", false, false, "IDLE", 2, 2, 0, false),
                true,
                true
            ),
            vec![Kind::Up]
        );
    }
}
