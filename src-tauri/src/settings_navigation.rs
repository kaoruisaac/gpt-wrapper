//! One-shot, allowlisted navigation requests; tray opens never request a page.
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub revision: u64,
    pub target: Option<&'static str>,
}

#[derive(Default)]
pub struct Navigation {
    revision: u64,
    pending: bool,
}

impl Navigation {
    pub fn devices(&mut self) -> u64 {
        self.revision += 1;
        self.pending = true;
        self.revision
    }

    pub fn cancel(&mut self, revision: u64) {
        if self.revision == revision {
            self.pending = false;
        }
    }

    pub fn take(&mut self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            target: std::mem::take(&mut self.pending).then_some("devices"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_default_and_restore_have_no_target() {
        let mut n = Navigation::default();
        assert_eq!(n.take().target, None);
        n.devices();
        assert_eq!(n.take().target, Some("devices"));
        assert_eq!(n.take().target, None);
    }

    #[test]
    fn clicks_during_creation_coalesce_and_ready_consumes_once() {
        let mut n = Navigation::default();
        n.devices();
        n.devices();
        let first = n.take();
        assert_eq!(first.revision, 2);
        assert_eq!(first.target, Some("devices"));
        assert_eq!(n.take().target, None);
        n.devices();
        let next = n.take();
        assert!(next.revision > first.revision);
        assert_eq!(next.target, Some("devices"));
        assert_eq!(n.take().target, None);
    }

    #[test]
    fn failed_open_does_not_leave_a_stale_target_or_cancel_a_newer_click() {
        let mut n = Navigation::default();
        let failed = n.devices();
        n.cancel(failed);
        assert_eq!(n.take().target, None);
        let old = n.devices();
        n.devices();
        n.cancel(old);
        assert_eq!(n.take().target, Some("devices"));
    }
}
