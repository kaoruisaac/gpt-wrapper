//! BTF/1. Bounded, connection-local framing, independent of notification boundaries.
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
        || data.is_empty()
        || data.len() > limit(kind)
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
fn limit(kind: u8) -> usize {
    if kind == AUDIO {
        688
    } else {
        768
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
            || total == 0
            || total > limit(kind)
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
        *high = (*high).max(id);
        self.retired
            .retain(|(kind, id), _| self.highest[*kind as usize].saturating_sub(*id) < 256);
        self.pending
            .retain(|(kind, id), _| self.highest[*kind as usize].saturating_sub(*id) < 256);
        if !self.pending.contains_key(&key) && self.pending.len() >= 4 {
            self.drops += 1;
            return None;
        }
        let p = self.pending.entry(key).or_insert_with(|| Pending {
            at: now,
            total,
            count,
            parts: BTreeMap::new(),
        });
        if p.total != total
            || p.count != count
            || p.parts.contains_key(&index)
            || p.parts.values().map(Vec::len).sum::<usize>() + packet.len() - HEADER > total
        {
            self.pending.remove(&key);
            self.retired.insert(key, now);
            self.drops += 1;
            return None;
        }
        p.parts.insert(index, packet[HEADER..].to_vec());
        if p.parts.len() != count {
            return None;
        }
        let p = self.pending.remove(&key)?;
        self.retired.insert(key, now);
        let data: Vec<u8> = p.parts.into_values().flatten().collect();
        if data.len() != total || (kind == AUDIO && total != 688) {
            self.drops += 1;
            return None;
        }
        Some((kind, data))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mtu_and_order_and_duplicates() {
        for mtu in [20, 182, 244, 509] {
            let data = vec![7; 688];
            let fragments = encode(AUDIO, 1, &data, mtu).unwrap();
            assert!(fragments.iter().all(|p| p.len() <= mtu));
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
