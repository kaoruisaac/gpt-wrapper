//! Display-only state. No control authorization or device I/O belongs here.
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Unknown,
    Inactive,
    Offline,
    AudioUnready,
    Online,
}

impl Status {
    pub fn current(selected: bool, online: bool, audio: bool) -> Self {
        match (selected, online, audio) {
            (false, _, _) => Self::Inactive,
            (true, false, _) => Self::Offline,
            (true, true, false) => Self::AudioUnready,
            (true, true, true) => Self::Online,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub status: Status,
    pub transport: Option<&'static str>,
    pub revision: u64,
}

pub struct Cache {
    snapshot: Snapshot,
    // Private identity detects switching equally healthy selected devices.
    selected: Option<String>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            snapshot: Snapshot {
                status: Status::Unknown,
                transport: None,
                revision: 0,
            },
            selected: None,
        }
    }
}

impl Cache {
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.clone()
    }

    pub fn update(
        &mut self,
        selected: Option<String>,
        status: Status,
        transport: Option<&'static str>,
    ) -> Option<Snapshot> {
        if self.selected == selected
            && self.snapshot.status == status
            && self.snapshot.transport == transport
        {
            return None;
        }
        self.selected = selected;
        self.snapshot = Snapshot {
            status,
            transport,
            revision: self.snapshot.revision + 1,
        };
        Some(self.snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truth_table_prioritizes_selection_then_link_then_audio() {
        for selected in [false, true] {
            for online in [false, true] {
                for audio in [false, true] {
                    let expected = if !selected {
                        Status::Inactive
                    } else if !online {
                        Status::Offline
                    } else if !audio {
                        Status::AudioUnready
                    } else {
                        Status::Online
                    };
                    assert_eq!(Status::current(selected, online, audio), expected);
                }
            }
        }
    }

    #[test]
    fn cache_deduplicates_and_tracks_link_audio_identity_transport_and_recovery() {
        let mut c = Cache::default();
        assert_eq!(c.snapshot().status, Status::Unknown);
        for (index, (id, status, transport)) in [
            (None, Status::Inactive, None),
            (Some("a"), Status::Offline, Some("wifi")),
            (Some("a"), Status::AudioUnready, Some("wifi")),
            (Some("a"), Status::Online, Some("wifi")),
            (Some("b"), Status::Online, Some("wifi")),
            (Some("b"), Status::Online, Some("ble")),
            (None, Status::Unknown, None),
            (None, Status::Inactive, None),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = id.map(str::to_owned);
            let s = c.update(selected.clone(), status, transport).unwrap();
            assert_eq!(s.revision, index as u64 + 1);
            assert!(c.update(selected, status, transport).is_none());
            let payload = serde_json::to_value(s).unwrap();
            assert_eq!(payload.as_object().unwrap().len(), 3);
        }
    }
}
