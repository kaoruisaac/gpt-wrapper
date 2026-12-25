//! BTF/1. Bounded, connection-local framing, independent of notification boundaries.
use super::{audio::AudioFormat, store::Transport};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
pub const HEADER: usize = 12;
pub const CONTROL: u8 = 1;
pub const AUDIO: u8 = 2;
const TTL: Duration = Duration::from_millis(200);
struct Pending {
    at: Instant,
    total: usize,
    count: usize,
    received: usize,
    parts: BTreeMap<usize, Vec<u8>>,
}
#[derive(Default)]
pub struct Decoder {
    pending: BTreeMap<(u8, u32), Pending>,
    retired: BTreeMap<(u8, u32), Instant>,
    pub drops: u64,
    highest: [u32; 3],
}
pub fn encode(kind: u8, id: u32, data: &[u8], payload: usize) -> Option<Vec<Vec<u8>>> {
    if id == 0
        || !matches!(kind, CONTROL | AUDIO)
        || !allowed_size(kind, data.len())
        || payload <= HEADER
    {
        return None;
    }
    let capacity = (payload.min(512) - HEADER).min(255);
    let count = data.len().div_ceil(capacity);
    if count > 128 {
        return None;
    }
    Some(
        data.chunks(capacity)
            .enumerate()
            .map(|(index, part)| {
                let mut out = vec![b'B', b'T', 1, kind];
                out.extend(id.to_be_bytes());
                out.extend([index as u8, count as u8]);
                out.extend((data.len() as u16).to_be_bytes());
                out.extend(part);
                out
            })
            .collect(),
    )
}
fn allowed_size(kind: u8, len: usize) -> bool {
    match kind {
        AUDIO => AudioFormat::from_size(len, Transport::Ble).is_some(),
        CONTROL => (1..=768).contains(&len),
        _ => false,
    }
}
impl Decoder {
    pub fn receive(&mut self, packet: &[u8], now: Instant) -> Option<(u8, Vec<u8>)> {
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.at) >= TTL)
            .map(|(k, _)| *k)
            .collect();
        for key in expired {
            self.pending.remove(&key);
            self.retired.insert(key, now);
            self.drops += 1;
        }

        if packet.len() <= HEADER || packet.len() > 512 || packet[..3] != *b"BT\x01" {
            self.drops += 1;
            return None;
        }
        let kind = packet[3];
        let id = u32::from_be_bytes(packet[4..8].try_into().ok()?);
        let key = (kind, id);
        let index = packet[8] as usize;
        let count = packet[9] as usize;
        let total = u16::from_be_bytes(packet[10..12].try_into().ok()?) as usize;
        if !matches!(kind, CONTROL | AUDIO)
            || id == 0
            || count == 0
            || count > 128
            || index >= count
            || !allowed_size(kind, total)
            || count > total
            || packet.len() - HEADER > total
            || self.retired.contains_key(&key)
        {
            self.drops += 1;
            return None;
        }
        let high = &mut self.highest[kind as usize];
        if high.saturating_sub(id) >= 256 {
            self.drops += 1;
            return None;
        }
        // Fragments of the same frame share a high-water mark. Rewalk the
        // replay window only when it can actually have advanced.
        if id > *high {
            *high = id;
            self.retired
                .retain(|(kind, id), _| self.highest[*kind as usize].saturating_sub(*id) < 256);
            self.pending
                .retain(|(kind, id), _| self.highest[*kind as usize].saturating_sub(*id) < 256);
        }
        if !self.pending.contains_key(&key) && self.pending.len() >= 4 {
            self.drops += 1;
            return None;
        }
        let p = self.pending.entry(key).or_insert_with(|| Pending {
            at: now,
            total,
            count,
            received: 0,
            parts: BTreeMap::new(),
        });
        if p.total != total
            || p.count != count
            || p.parts.contains_key(&index)
            || p.received + packet.len() - HEADER > total
        {
            self.pending.remove(&key);
            self.retired.insert(key, now);
            self.drops += 1;
            return None;
        }
        p.received += packet.len() - HEADER;
        p.parts.insert(index, packet[HEADER..].to_vec());
        if p.parts.len() != count {
            return None;
        }
        let p = self.pending.remove(&key)?;
        self.retired.insert(key, now);
        if p.received != total {
            self.drops += 1;
            return None;
        }
        let mut data = Vec::with_capacity(total);
        for part in p.parts.into_values() {
            data.extend_from_slice(&part);
        }
        Some((kind, data))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_ble_audio_and_control_reassemble_without_loss() {
        use super::super::audio::ADPCM_PACKET;
        for payload in [20, 182, 244] {
            let mut decoder = Decoder::default();
            let audio = vec![9; ADPCM_PACKET];
            let control = b"P6|simulated-control";
            let mut times = Vec::new();
            for id in 1..=500 {
                let mut fragments = encode(AUDIO, id, &audio, payload).unwrap();
                let commands = encode(CONTROL, id, control, payload).unwrap();
                let start = Instant::now();
                let last = fragments.pop().unwrap();
                for part in fragments {
                    assert!(decoder.receive(&part, start).is_none());
                }
                let event = commands
                    .iter()
                    .filter_map(|part| decoder.receive(part, start))
                    .collect::<Vec<_>>();
                assert_eq!(event, vec![(CONTROL, control.to_vec())]);
                assert_eq!(decoder.receive(&last, start), Some((AUDIO, audio.clone())));
                times.push(start.elapsed().as_nanos());
            }
            assert_eq!(decoder.drops, 0);
            times.sort_unstable();
            eprintln!(
                "synthetic BTF payload={payload} n=500 p50_ns={} p95_ns={}",
                times[249], times[474]
            );
        }
    }
    #[test]
    fn mtu_and_order_and_duplicates() {
        use super::super::audio::{ADPCM_PACKET, PCM_PACKET};
        for (mtu, pcm_count, adpcm_count) in [
            (23, 86, 27),
            (185, 5, 2),
            (226, 4, 2),
            (227, 4, 1),
            (247, 3, 1),
            (512, 3, 1),
        ] {
            for (size, expected) in [(ADPCM_PACKET, adpcm_count), (PCM_PACKET, pcm_count)] {
                let data = vec![7; size];
                let fragments = encode(AUDIO, 1, &data, mtu - 3).unwrap();
                assert_eq!(fragments.len(), expected, "MTU {mtu} size {size}");
                assert!(fragments.iter().all(|p| p.len() <= mtu - 3));
                let mut d = Decoder::default();
                let now = Instant::now();
                let mut result = None;
                for p in fragments.iter().rev() {
                    result = d.receive(p, now).or(result);
                }
                assert_eq!(result, Some((AUDIO, data)));
                assert!(d.receive(&fragments[0], now).is_none());
            }
        }
    }

    #[test]
    fn audio_size_truncation_duplicate_and_expiry() {
        use super::super::audio::ADPCM_PACKET;
        let now = Instant::now();
        let mut decoder = Decoder::default();
        for total in [0, 211, 213, 687, 689, 768] {
            assert!(encode(AUDIO, 1, &vec![0; total], 244).is_none());
            let mut invalid = encode(AUDIO, 1000, &[0; ADPCM_PACKET], 244)
                .unwrap()
                .remove(0);
            invalid[10..12].copy_from_slice(&(total as u16).to_be_bytes());
            assert!(decoder.receive(&invalid, now).is_none());
        }
        // An illegal far-future total must not advance the replay window.
        let mut truncated = encode(AUDIO, 1, &[0; ADPCM_PACKET], 244).unwrap().remove(0);
        truncated.pop();
        assert!(decoder.receive(&truncated, now).is_none());
        let duplicate = encode(AUDIO, 2, &[0; ADPCM_PACKET], 182).unwrap();
        for i in [0, 0, 1] {
            assert!(decoder.receive(&duplicate[i], now).is_none());
        }
        let expired = encode(AUDIO, 3, &[0; ADPCM_PACKET], 182).unwrap();
        assert!(decoder.receive(&expired[0], now).is_none());
        assert!(decoder.receive(&expired[1], now + TTL).is_none());
        let next = encode(AUDIO, 4, &[0; ADPCM_PACKET], 244).unwrap();
        assert_eq!(
            decoder.receive(&next[0], now + TTL),
            Some((AUDIO, vec![0; ADPCM_PACKET]))
        );
    }
    #[test]
    fn timeout_conflict_bounds_and_connection_isolation() {
        let now = Instant::now();
        let p = encode(CONTROL, 3, &vec![1; 300], 20).unwrap();
        let mut d = Decoder::default();
        assert!(d.receive(&p[0], now).is_none());
        assert!(d.receive(&p[1], now + TTL).is_none());
        assert!(d.receive(&p[0], now + TTL).is_none());
        let mut other = Decoder::default();
        for f in &p[..p.len() - 1] {
            assert!(other.receive(f, now).is_none());
        }
        assert!(other.receive(p.last().unwrap(), now).is_some());
        let mut d = Decoder::default();
        d.receive(&p[0], now);
        d.receive(&p[0], now);
        for f in &p[1..] {
            assert!(d.receive(f, now).is_none());
        }
        assert!(encode(AUDIO, 1, &vec![0; 689], 244).is_none());
        for n in 0..=HEADER {
            assert!(d.receive(&vec![0; n], now).is_none());
        }
    }
}
