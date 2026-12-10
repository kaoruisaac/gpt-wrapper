//! P8AU and a bounded, fail-closed WASAPI/CoreAudio bridge. PCM export requires separate explicit one-shot pipeline activation.
use super::{control::Replay, ima_adpcm, store::Transport, wire::unhex};
use crate::audio_diagnostics as diagnostics;
use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit, Nonce, Tag};
use cpal::traits::DeviceTrait;
#[cfg(windows)]
use cpal::traits::{HostTrait, StreamTrait};
use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
#[cfg(windows)]
use std::{sync::atomic::AtomicBool, thread};
use zeroize::{Zeroize, Zeroizing};

#[cfg(target_os = "macos")]
mod macos_stream;
#[cfg(target_os = "macos")]
pub(super) use macos_stream::{start, stop_and_release, RETIRE_ATTEMPTS, RETIRE_INTERVAL};

const HEADER: usize = 32;
const TAG: usize = 16;
const PCM: usize = 640;
pub(super) const PCM_PACKET: usize = HEADER + PCM + TAG;
pub(super) const ADPCM_PACKET: usize = HEADER + ima_adpcm::BLOCK + TAG;

#[derive(Clone, Copy)]
pub(super) enum AudioFormat {
    Pcm = 0,
    Adpcm = 1,
}
impl AudioFormat {
    pub(super) fn from_size(size: usize, transport: Transport) -> Option<Self> {
        match size {
            PCM_PACKET => Some(Self::Pcm),
            ADPCM_PACKET if transport == Transport::Ble => Some(Self::Adpcm),
            _ => None,
        }
    }

    fn wire(self) -> u8 {
        self as u8 + 1
    }
}

pub struct Codec {
    cipher: Aes256Gcm,
    material: [u8; 44],
    device: Vec<u8>,
    replay: Replay,
}
impl Drop for Codec {
    fn drop(&mut self) {
        self.material.zeroize();
    }
}
impl Codec {
    pub fn new(key: &[u8], device: &str, dn: &str, hn: &str) -> Option<Self> {
        let context = unhex(&format!("{}{dn}{hn}", device.to_ascii_lowercase()), 22).ok()?;
        let mut material = [0; 44];
        Hkdf::<Sha256>::new(Some(&context), key)
            .expand(b"GPTW-P8-AUDIO-v1", &mut material)
            .ok()?;
        Some(Self {
            cipher: Aes256Gcm::new_from_slice(&material[..32]).ok()?,
            material,
            device: context[..6].to_vec(),
            replay: Replay::default(),
        })
    }
    fn decode(
        &mut self,
        packet: &[u8],
        segment: u32,
        transport: Transport,
    ) -> Option<(u64, AudioFormat, [f32; 320])> {
        let format = AudioFormat::from_size(packet.len(), transport)?;
        if &packet[..5] != b"P8AU\x01"
            || packet[5] != format.wire()
            || packet[6..12] != self.device
            || packet[12..20] != self.material[36..44]
            || u32::from_be_bytes(packet[28..32].try_into().ok()?) != segment
            || segment == 0
        {
            return None;
        }
        let seq = u64::from_be_bytes(packet[20..28].try_into().ok()?);
        if seq >= 1u64 << 32 {
            return None;
        }
        let mut iv = [0; 12];
        iv[..4].copy_from_slice(&self.material[32..36]);
        iv[4..].copy_from_slice(&packet[20..28]);
        let tag_at = packet.len() - TAG;
        let mut plaintext = Zeroizing::new([0; PCM]);
        let plain = &mut plaintext[..tag_at - HEADER];
        plain.copy_from_slice(&packet[HEADER..tag_at]);
        self.cipher
            .decrypt_in_place_detached(
                Nonce::from_slice(&iv),
                &packet[..HEADER],
                plain,
                Tag::from_slice(&packet[tag_at..]),
            )
            .ok()?;
        let mut pcm = [0.; 320];
        match format {
            AudioFormat::Pcm => {
                for (out, bytes) in pcm.iter_mut().zip(plain.chunks_exact(2)) {
                    *out = i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.;
                }
            }
            AudioFormat::Adpcm => {
                let samples = Zeroizing::new(ima_adpcm::decode(plain)?);
                for (out, sample) in pcm.iter_mut().zip(samples.iter()) {
                    *out = *sample as f32 / 32768.;
                }
            }
        }
        // An invalid tag or malformed block cannot consume a sequence.
        self.replay.accept(seq).then_some((seq, format, pcm))
    }
}
static CALLBACK_LOCK_MISSES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct BleSegmentStats {
    generation: u64,
    segment: u32,
    opened: Instant,
    closed: Option<Instant>,
    first_frame: Option<Instant>,
    last_frame: Option<Instant>,
    first_playout: Option<Instant>,
    range: Option<(u64, u64)>,
    authenticated: [u64; 2],
    decode_drops: u64,
    reordered: u64,
    late: u64,
    underruns: u64,
    lock_misses: u64,
}

impl BleSegmentStats {
    fn record(&mut self, seq: u64, format: AudioFormat, late: bool) {
        let now = Instant::now();
        self.first_frame.get_or_insert(now);
        self.last_frame = Some(now);
        if let Some((min, max)) = self.range {
            self.reordered += u64::from(seq < max);
            self.range = Some((min.min(seq), max.max(seq)));
        } else {
            self.range = Some((seq, seq));
        }
        self.authenticated[format as usize] += 1;
        self.late += u64::from(late);
    }

    fn log(self, phase: &str, underruns: u64, misses: u64, overwritten: u64) {
        let elapsed = |at: Instant| at.duration_since(self.opened).as_millis();
        let missing = self.range.map_or(0, |(lo, hi)| {
            (hi - lo + 1).saturating_sub(self.authenticated.iter().sum())
        });
        diagnostics::log(
            "bleAudioSegment",
            json!({
                "phase": phase, "generation": self.generation, "segment": self.segment,
                "elapsedMs": elapsed(self.closed.unwrap_or_else(Instant::now)),
                "firstFrameMs": self.first_frame.map(elapsed),
                "lastFrameMs": self.last_frame.map(elapsed),
                "firstPlayoutMs": self.first_playout.map(elapsed),
                "firstSequence": self.range.map(|(lo, _)| lo),
                "lastSequence": self.range.map(|(_, hi)| hi),
                "pcm": self.authenticated[AudioFormat::Pcm as usize],
                "adpcm": self.authenticated[AudioFormat::Adpcm as usize],
                "decodeDrops": self.decode_drops, "sequenceHoles": missing,
                "reordered": self.reordered, "playoutLate": self.late,
                "underruns": underruns, "callbackLockMisses": misses,
                "summariesOverwritten": overwritten,
            }),
        );
    }
}

pub struct Bridge {
    pub status: String,
    pub route_label: Option<String>,
    pub recheck: bool,
    #[cfg(target_os = "macos")]
    force_recheck: bool,
    #[cfg(target_os = "macos")]
    checking_recheck: bool,
    #[cfg(target_os = "macos")]
    generation: Option<Arc<macos_stream::Generation>>,
    pub token: String,
    pub segment: u32,
    pub gate: bool,
    pub control_seen: Instant,
    os_epoch: u64,
    gate_opened: Instant,
    queue: BTreeMap<u64, [f32; 320]>,
    samples: VecDeque<f32>,
    expected: Option<u64>,
    last_audio: Instant,
    callback_at: Instant,
    target: usize,
    next_target: usize,
    limiter: f32,
    pub valid: u64,
    pub rejected: u64,
    pub underruns: u64,
    pub max_queue: usize,
    pub peak: f32,
    pub square_sum: f64,
    pub sample_count: u64,
    rendered_frames: u64,
    pipeline: Option<Arc<super::audio_pipeline::Session>>,
    ble_segment: Option<BleSegmentStats>,
    ble_completed: Option<BleSegmentStats>,
    ble_summary_overwrites: u64,
}
impl Default for Bridge {
    fn default() -> Self {
        Self {
            status: "Starting".into(),
            route_label: None,
            recheck: false,
            #[cfg(target_os = "macos")]
            force_recheck: false,
            #[cfg(target_os = "macos")]
            checking_recheck: false,
            #[cfg(target_os = "macos")]
            generation: None,
            token: String::new(),
            segment: 0,
            gate: false,
            control_seen: Instant::now(),
            os_epoch: 0,
            gate_opened: Instant::now(),
            queue: BTreeMap::new(),
            samples: VecDeque::with_capacity(960),
            expected: None,
            last_audio: Instant::now(),
            callback_at: Instant::now(),
            target: 4,
            next_target: 4,
            limiter: 1.,
            valid: 0,
            rejected: 0,
            underruns: 0,
            max_queue: 0,
            peak: 0.,
            square_sum: 0.,
            sample_count: 0,
            rendered_frames: 0,
            pipeline: None,
            ble_segment: None,
            ble_completed: None,
            ble_summary_overwrites: 0,
        }
    }
}
impl Bridge {
    pub(super) fn diagnostic_summary(&self) -> Value {
        let rms = if self.sample_count == 0 {
            0.
        } else {
            (self.square_sum / self.sample_count as f64).sqrt()
        };
        json!({
            "gate": self.gate, "callbackAgeMs": self.callback_at.elapsed().as_millis(),
            "ready": self.ready(), "validPacketsTotal": self.valid, "rejectedPacketsTotal": self.rejected,
            "outputFramesDuringGateTotal": self.rendered_frames, "resampledFramesTotal": self.sample_count,
            "underrunsTotal": self.underruns, "peakTotal": self.peak, "rmsTotal": rms,
            "pcmStalled": self.audio_stalled(),
        })
    }
    pub(super) fn request_recheck(&mut self, automatic: bool) {
        self.close();
        #[cfg(target_os = "macos")]
        {
            self.force_recheck |= !automatic;
        }
        #[cfg(windows)]
        {
            let _ = automatic;
            self.status = "Starting".into();
            self.route_label = None;
        }
        self.recheck = true;
    }
    pub fn ready(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.checking_recheck || self.generation.as_ref().is_some_and(|g| !g.active()) {
            return false;
        }
        !self.recheck
            && self.status == "Ready"
            && self.callback_at.elapsed() < Duration::from_millis(500)
    }
    pub fn clear(&mut self) {
        if let Some(s) = &self.pipeline {
            if s.active()
                && (!self.queue.is_empty() || !self.samples.is_empty() || self.expected.is_some())
            {
                s.resets.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.queue.clear();
        self.samples.clear();
        self.expected = None;
        self.limiter = 1.;
    }
    fn finish_ble_summary(&mut self) {
        if let Some(mut stats) = self.ble_segment.take() {
            stats.closed = Some(Instant::now());
            stats.underruns = self.underruns - stats.underruns;
            stats.lock_misses = CALLBACK_LOCK_MISSES.load(Ordering::Relaxed) - stats.lock_misses;
            self.ble_summary_overwrites += u64::from(self.ble_completed.replace(stats).is_some());
        }
    }
    pub fn close(&mut self) {
        if let Some(s) = &self.pipeline {
            s.finish(1);
        }
        self.finish_ble_summary();
        self.gate = false;
        self.clear();
    }
    pub fn permission(
        &mut self,
        token: &str,
        segment: u32,
        permit: bool,
        seen: Instant,
        ble_generation: Option<u64>,
    ) {
        if self.token != token || self.segment != segment {
            self.close();
            self.target = self.next_target;
        }
        self.token = token.into();
        self.segment = segment;
        self.control_seen = seen;
        if !permit {
            self.close();
        } else {
            if !self.gate {
                self.gate_opened = Instant::now();
                self.os_epoch = super::workstation::generation();
            }
            self.gate = self.ready();
            if self.gate {
                if let Some(s) = &self.pipeline {
                    s.begin(segment, ble_generation.is_some(), seen);
                }
            }
            if diagnostics::enabled() {
                if !self.gate {
                    // Retain the existing queue behavior if readiness changed here.
                    self.finish_ble_summary();
                } else if let Some(generation) = ble_generation {
                    self.ble_segment.get_or_insert_with(|| BleSegmentStats {
                        generation,
                        segment,
                        opened: Instant::now(),
                        closed: None,
                        first_frame: None,
                        last_frame: None,
                        first_playout: None,
                        range: None,
                        authenticated: [0; 2],
                        decode_drops: 0,
                        reordered: 0,
                        late: 0,
                        underruns: self.underruns,
                        lock_misses: CALLBACK_LOCK_MISSES.load(Ordering::Relaxed),
                    });
                }
            }
        }
    }
    pub fn audio_stalled(&self) -> bool {
        self.gate
            && self.gate_opened.elapsed() > Duration::from_millis(700)
            && self.last_audio.elapsed() > Duration::from_millis(700)
    }
    pub fn receive(&mut self, codec: &mut Codec, packet: &[u8], transport: Transport) {
        if !self.gate || !self.ready() || self.control_seen.elapsed() > Duration::from_secs(2) {
            self.close();
            return;
        }
        let Some((seq, format, pcm)) = codec.decode(packet, self.segment, transport) else {
            self.rejected += 1;
            if let Some(s) = &self.pipeline {
                if s.active() {
                    s.rejected.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(stats) = self.ble_segment.as_mut() {
                stats.decode_drops += 1;
            }
            self.clear();
            return;
        };
        let late = self.expected.is_some_and(|e| seq < e);
        if let Some(s) = &self.pipeline {
            s.decoded(seq, &pcm, matches!(format, AudioFormat::Adpcm), late);
        }
        if let Some(stats) = self.ble_segment.as_mut() {
            stats.record(seq, format, late);
        }
        if late {
            return;
        }
        if self.expected.is_some_and(|e| seq > e + 12) || self.queue.len() >= 12 {
            self.clear();
            self.next_target = (self.next_target + 1).min(10);
        }
        self.queue.insert(seq, pcm);
        self.max_queue = self.max_queue.max(self.queue.len());
        if let Some(s) = &self.pipeline {
            if s.active() {
                s.queue_high.fetch_max(self.queue.len(), Ordering::Relaxed);
            }
        }
        self.valid += 1;
        let gap = self.last_audio.elapsed();
        if gap > Duration::from_millis(35) && gap < Duration::from_millis(300) {
            self.next_target = (self.next_target + 1).min(10);
        }
        if self.valid % 500 == 0 && self.next_target > 2 {
            self.next_target -= 1;
        }
        self.last_audio = Instant::now();
    }
    fn next(&mut self) -> f32 {
        if !self.gate
            || self.control_seen.elapsed() > Duration::from_secs(2)
            || self.last_audio.elapsed() > Duration::from_millis(300)
        {
            self.clear();
            return 0.;
        }
        if let Some(sample) = self.samples.pop_front() {
            return sample;
        }
        if self.expected.is_none() {
            if self.queue.len() < self.target {
                return 0.;
            }
            self.expected = self.queue.first_key_value().map(|(&seq, _)| seq);
            if let Some(stats) = self.ble_segment.as_mut() {
                stats.first_playout.get_or_insert_with(Instant::now);
            }
        }
        let seq = self.expected.unwrap();
        self.expected = Some(seq + 1);
        let pcm = self.queue.remove(&seq).unwrap_or_else(|| {
            self.underruns += 1;
            if let Some(s) = &self.pipeline {
                if s.active() {
                    s.underruns.fetch_add(1, Ordering::Relaxed);
                }
            }
            self.next_target = (self.next_target + 1).min(10);
            [0.; 320]
        });
        let peak = pcm.iter().fold(0f32, |p, x| p.max(x.abs() * 3.9810717));
        let wanted = if peak > 0.94 { 0.94 / peak } else { 1. };
        self.limiter = if wanted < self.limiter {
            wanted
        } else {
            wanted.min(self.limiter + 0.015)
        };
        for i in 0..320 {
            let a = pcm[i] * 3.9810717 * self.limiter;
            let b = pcm[(i + 1).min(319)] * 3.9810717 * self.limiter;
            for k in 0..3 {
                let v = (a + (b - a) * k as f32 / 3.).clamp(-0.94, 0.94);
                self.peak = self.peak.max(v.abs());
                self.square_sum += (v as f64).powi(2);
                self.sample_count += 1;
                self.samples.push_back(v);
            }
        }
        self.samples.pop_front().unwrap_or(0.)
    }
}
struct BridgeLog {
    logged: Instant,
    last_valid: u64,
    last_status: String,
}

impl BridgeLog {
    fn new() -> Self {
        Self {
            logged: Instant::now(),
            last_valid: 0,
            last_status: String::new(),
        }
    }

    fn tick(&mut self, shared: &Mutex<Bridge>, elapsed: Duration) {
        if diagnostics::enabled() {
            let (finished, change) = shared
                .lock()
                .ok()
                .map(|mut b| {
                    let finished = b
                        .ble_completed
                        .take()
                        .map(|stats| (stats, std::mem::take(&mut b.ble_summary_overwrites)));
                    let change = if self.last_status == b.status {
                        None
                    } else {
                        self.last_status.clone_from(&b.status);
                        Some(json!({"status": b.status, "elapsedMs": elapsed.as_millis(),
                        "bridge": b.diagnostic_summary()}))
                    };
                    (finished, change)
                })
                .unwrap_or_default();
            if let Some((stats, overwritten)) = finished {
                stats.log("end", stats.underruns, stats.lock_misses, overwritten);
            }
            if let Some(change) = change {
                diagnostics::log("bridgeState", change);
            }
        }
        if self.logged.elapsed() >= Duration::from_secs(10) {
            self.logged = Instant::now();
            if diagnostics::enabled() {
                let active = shared.lock().ok().and_then(|b| {
                    Some((
                        b.ble_segment?,
                        b.underruns,
                        CALLBACK_LOCK_MISSES.load(Ordering::Relaxed),
                    ))
                });
                if let Some((stats, underruns, lock_misses)) = active {
                    stats.log(
                        "active",
                        underruns - stats.underruns,
                        lock_misses - stats.lock_misses,
                        0,
                    );
                }
            }
            let summary = shared.lock().ok().and_then(|b| {
                if b.valid == self.last_valid { return None; }
                self.last_valid = b.valid;
                if diagnostics::enabled() {
                    Some(b.diagnostic_summary())
                } else {
                    #[cfg(windows)]
                    {
                        let rms = if b.sample_count > 0 { (b.square_sum / b.sample_count as f64).sqrt() } else { 0. };
                        eprintln!("[esp32-audio] valid={} rejected={} underruns={} max_queue={} peak={:.4} rms={:.4} limiter={:.4}",
                            b.valid, b.rejected, b.underruns, b.max_queue, b.peak, rms, b.limiter);
                    }
                    None
                }
            });
            if let Some(summary) = summary {
                diagnostics::log("bridgeAudio", summary);
            }
        }
    }
}

#[cfg(windows)]
pub fn start(shared: Arc<Mutex<Bridge>>, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        let pipeline = super::audio_pipeline::launch(stop.clone());
        if let Ok(mut b) = shared.lock() {
            b.pipeline = pipeline;
        }
        let mut stream: Option<(cpal::Stream, Option<String>)> = None;
        let mut opened = Instant::now();
        let mut retry = true;
        let mut log = BridgeLog::new();
        while !stop.load(Ordering::SeqCst) {
            if let Ok(mut b) = shared.lock() {
                retry |= std::mem::take(&mut b.recheck);
            }
            if retry {
                opened = Instant::now();
                retry = false;
                if stream.take().is_some() && diagnostics::enabled() {
                    diagnostics::log("bridgeStreamStopped", json!({"reason": "recheck"}));
                }
                if let Ok(mut b) = shared.lock() {
                    b.close();
                    b.status = "Starting".into();
                    b.route_label = None;
                }
                match open(shared.clone()) {
                    Ok(s) => stream = Some(s),
                    Err(reason) => {
                        if let Ok(mut b) = shared.lock() {
                            b.close();
                            b.status = format!("Unavailable: {reason}");
                        }
                    }
                }
            }
            if stream.is_some() {
                if let Ok(mut b) = shared.lock() {
                    if (b.status == "Ready" && b.callback_at.elapsed() > Duration::from_millis(500))
                        || (b.status == "Starting" && opened.elapsed() > Duration::from_secs(2))
                    {
                        b.close();
                        b.status = "Unavailable: callback_stalled".into();
                    }
                }
            }
            log.tick(&shared, opened.elapsed());
            thread::sleep(Duration::from_millis(50));
        }
        if let Ok(mut b) = shared.lock() {
            b.close();
            b.status = "Unavailable: stopped".into();
        }
        drop(stream);
        if diagnostics::enabled() {
            diagnostics::log("bridgeStreamStopped", json!({"reason": "workerStopped"}));
        }
    });
}
#[cfg(windows)]
fn cable_device(name: &str, direction: &str) -> bool {
    name.starts_with(&format!("CABLE {direction} (")) && name.contains("VB-Audio")
}

// Count both inventories before diagnosing absence; a broken half-install is an error.
#[cfg(any(windows, test))]
fn validate_cable_counts(outputs: usize, inputs: usize) -> Result<(), &'static str> {
    match (outputs, inputs) {
        (0, 0) => Err("cable_missing"),
        (0, _) => Err("cable_input_missing"),
        (_, 0) => Err("cable_output_missing"),
        (1, 1) => Ok(()),
        _ => Err("cable_ambiguous"),
    }
}

// WASAPI keeps the existing callback lifecycle. Both backends use render_ready.
#[cfg(any(windows, test))]
fn render_output<T: cpal::SizedSample + cpal::FromSample<f32>>(
    out: &mut [T],
    channels: usize,
    shared: &Mutex<Bridge>,
    log_lock_misses: bool,
    track: bool,
) -> u64 {
    out.fill(T::from_sample(0.));
    if let Ok(mut b) = shared.try_lock() {
        b.callback_at = Instant::now();
        if b.status == "Starting" {
            b.status = "Ready".into();
        }
        if b.status != "Ready" {
            b.close();
            return 0;
        }
        render_ready(out, channels, &mut b, track)
    } else {
        if log_lock_misses {
            CALLBACK_LOCK_MISSES.fetch_add(1, Ordering::Relaxed);
        }
        1
    }
}

fn render_ready<T: cpal::SizedSample + cpal::FromSample<f32>>(
    out: &mut [T],
    channels: usize,
    b: &mut Bridge,
    track: bool,
) -> u64 {
    let mut capture_flags = 0;
    if b.gate && (b.os_epoch != super::workstation::generation() || !super::workstation::ready()) {
        b.close();
        return capture_flags;
    }
    if b.gate {
        b.rendered_frames += (out.len() / channels) as u64;
    }
    if track && b.expected.is_none() {
        capture_flags |= 2;
    }
    if track
        && (!b.gate
            || b.control_seen.elapsed() > Duration::from_secs(2)
            || b.last_audio.elapsed() > Duration::from_millis(300))
    {
        capture_flags |= 4;
    }
    for frame in out.chunks_mut(channels) {
        let v = b.next();
        for sample in frame {
            *sample = T::from_sample(v);
        }
    }
    capture_flags
}

fn output_config(
    device: &cpal::Device,
) -> Result<(cpal::StreamConfig, cpal::SampleFormat), &'static str> {
    let supported = device
        .supported_output_configs()
        .map_err(|_| "format_failed")?
        .find(|c| {
            c.min_sample_rate().0 <= 48000
                && c.max_sample_rate().0 >= 48000
                && c.channels() >= 1
                && matches!(
                    c.sample_format(),
                    cpal::SampleFormat::F32 | cpal::SampleFormat::I16 | cpal::SampleFormat::U16
                )
        })
        .ok_or("48khz_unavailable")?
        .with_sample_rate(cpal::SampleRate(48000));
    let format = supported.sample_format();
    let mut config = supported.config();
    // The native host chooses its supported block size. DSP is always 960
    // samples per 20ms, regardless of callback slicing by the driver.
    config.buffer_size = cpal::BufferSize::Default;
    Ok((config, format))
}

#[cfg(windows)]
fn open(shared: Arc<Mutex<Bridge>>) -> Result<(cpal::Stream, Option<String>), &'static str> {
    let host = cpal::default_host();
    let (device, capture_label, identity) = {
        let mut outputs = Vec::new();
        for d in host.output_devices().map_err(|_| "enumeration_failed")? {
            let name = d.name().map_err(|_| "enumeration_failed")?;
            if cable_device(&name, "Input") {
                outputs.push(d);
            }
        }
        let mut inputs = 0;
        for d in host.input_devices().map_err(|_| "enumeration_failed")? {
            let name = d.name().map_err(|_| "enumeration_failed")?;
            if cable_device(&name, "Output") {
                inputs += 1;
            }
        }
        validate_cable_counts(outputs.len(), inputs)?;
        (outputs.remove(0), None::<String>, None::<String>)
    };
    let (config, format) = output_config(&device)?;
    let channels = config.channels as usize;
    fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
        device: &cpal::Device,
        config: &cpal::StreamConfig,
        shared: Arc<Mutex<Bridge>>,
        channels: usize,
    ) -> Result<cpal::Stream, &'static str>
    where
        f32: cpal::FromSample<T>,
    {
        let failed = shared.clone();
        let pipeline = shared.lock().ok().and_then(|b| b.pipeline.clone());
        let log_lock_misses = diagnostics::enabled();
        device
            .build_output_stream(
                config,
                move |out: &mut [T], _| {
                    let capture_flags = render_output(
                        out,
                        channels,
                        &shared,
                        log_lock_misses,
                        pipeline.as_ref().is_some_and(|s| s.active()),
                    );
                    if let Some(s) = &pipeline {
                        s.rendered(out, capture_flags);
                    }
                },
                move |_| {
                    if let Ok(mut b) = failed.lock() {
                        b.close();
                        b.status = "Unavailable: output_failed".into();
                    }
                },
                None,
            )
            .map_err(|_| "output_open_failed")
    }
    if let Some(s) = shared.lock().ok().and_then(|b| b.pipeline.clone()) {
        s.output(
            config.sample_rate.0,
            config.channels,
            format!("{format:?}"),
            identity.clone(),
            capture_label.clone().or_else(|| device.name().ok()),
        );
    }
    let shared_label = shared.clone();
    let stream = match format {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, shared, channels),
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, shared, channels),
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, shared, channels),
        _ => Err("format_unsupported"),
    }?;
    if diagnostics::enabled() {
        diagnostics::log(
            "bridgeStreamOpened",
            json!({
                "endpointUid": identity, "endpointName": capture_label,
                "sampleRate": config.sample_rate.0, "channels": channels,
                "selection": "explicitLoopback",
            }),
        );
    }
    shared_label
        .lock()
        .map_err(|_| "worker_failed")?
        .route_label = capture_label;
    stream.play().map_err(|_| "output_start_failed")?;
    Ok((stream, identity))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_callback_lock_miss_writes_actual_format_silence() {
        let shared = Mutex::new(Bridge::default());
        let _held = shared.lock().unwrap();
        let mut signed = [123i16; 256];
        let flags = render_output(&mut signed, 2, &shared, false, true);
        assert_eq!(flags, 1);
        assert!(signed.iter().all(|&x| x == 0));
        let mut unsigned = [123u16; 256];
        assert_eq!(render_output(&mut unsigned, 2, &shared, false, true), 1);
        assert!(unsigned.iter().all(|&x| x == 32768));
        let mut float = [1f32; 256];
        assert_eq!(render_output(&mut float, 2, &shared, false, true), 1);
        assert!(float.iter().all(|&x| x == 0.));
    }

    #[test]
    fn cable_inventory_distinguishes_absence_from_broken_install() {
        assert_eq!(validate_cable_counts(0, 0), Err("cable_missing"));
        assert_eq!(validate_cable_counts(0, 1), Err("cable_input_missing"));
        assert_eq!(validate_cable_counts(1, 0), Err("cable_output_missing"));
        assert_eq!(validate_cable_counts(1, 1), Ok(()));
        for (outputs, inputs) in [(2, 1), (1, 2), (2, 2)] {
            assert_eq!(
                validate_cable_counts(outputs, inputs),
                Err("cable_ambiguous")
            );
        }
    }
    #[test]
    fn ready_requires_callback_and_no_pending_recheck() {
        let mut b = Bridge::default();
        assert!(!b.ready());
        b.status = "Ready".into();
        assert!(b.ready());
        b.recheck = true;
        assert!(!b.ready());
        b.recheck = false;
        b.callback_at = Instant::now() - Duration::from_secs(1);
        assert!(!b.ready());
        b.status = "Unavailable: unknown".into();
        b.callback_at = Instant::now();
        assert!(!b.ready());
    }
    #[test]
    fn prototype_packet_and_bad_tag_cannot_poison_replay() {
        let f: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/p8au.json")).unwrap();
        let packet = unhex(f["packet"].as_str().unwrap(), 688).unwrap();
        let mut c = Codec::new(
            &(0u8..32).collect::<Vec<_>>(),
            "AABBCCDDEEFF",
            "0011223344556677",
            "8899aabbccddeeff",
        )
        .unwrap();
        assert_eq!(super::super::wire::hex(&c.material),"6d65cb0acfe465ea34a0e867459ab7c6344954fd7e28def83e183d9a729c50e319d18a4cd8ccd9ef30ecf20c");
        let mut corrupt = packet.clone();
        corrupt[687] ^= 1;
        assert!(c.decode(&corrupt, 1, Transport::Wifi).is_none());
        assert!(c.decode(&packet, 2, Transport::Wifi).is_none());
        let (_, _, samples) = c.decode(&packet, 1, Transport::Wifi).unwrap();
        let expected = unhex(f["pcm"].as_str().unwrap(), 640).unwrap();
        for (sample, bytes) in samples.iter().zip(expected.chunks_exact(2)) {
            assert_eq!(
                *sample,
                i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.
            );
        }
        use sha2::Digest;
        assert_eq!(
            super::super::wire::hex(&Sha256::digest(&packet)),
            f["sha256"].as_str().unwrap()
        );
        assert!(c.decode(&packet, 1, Transport::Wifi).is_none());
    }
    fn adpcm_fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/p8au-adpcm.json")).unwrap()
    }

    fn fixture_codec() -> Codec {
        Codec::new(
            &(0u8..32).collect::<Vec<_>>(),
            "AABBCCDDEEFF",
            "0011223344556677",
            "8899aabbccddeeff",
        )
        .unwrap()
    }

    // Construct authenticated failure cases for an isolated decoder each time.
    fn authenticated_packet(
        codec: &Codec,
        format: u8,
        seq: u64,
        segment: u32,
        plain: &[u8],
    ) -> Vec<u8> {
        let mut header = *b"P8AU\x01\x00__________________________";
        header[5] = format;
        header[6..12].copy_from_slice(&codec.device);
        header[12..20].copy_from_slice(&codec.material[36..44]);
        header[20..28].copy_from_slice(&seq.to_be_bytes());
        header[28..32].copy_from_slice(&segment.to_be_bytes());
        let mut iv = [0; 12];
        iv[..4].copy_from_slice(&codec.material[32..36]);
        iv[4..].copy_from_slice(&header[20..28]);
        let mut out = header.to_vec();
        out.extend_from_slice(plain);
        let tag = codec
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(&iv), &header, &mut out[32..])
            .unwrap();
        out.extend_from_slice(&tag);
        out
    }

    #[test]
    fn adpcm_known_answer_and_transport_binding() {
        use sha2::Digest;
        let f = adpcm_fixture();
        let packet = unhex(f["packet"].as_str().unwrap(), ADPCM_PACKET).unwrap();
        let expected = unhex(f["vectors"][0]["decoded"].as_str().unwrap(), PCM).unwrap();
        let mut codec = fixture_codec();
        // Valid ciphertext still cannot cross into the Wi-Fi codec path.
        assert!(codec.decode(&packet, 1, Transport::Wifi).is_none());
        let (seq, format, samples) = codec.decode(&packet, 1, Transport::Ble).unwrap();
        assert_eq!(seq, 1);
        assert!(matches!(format, AudioFormat::Adpcm));
        assert_eq!(samples.len() * 1000 / 16000, 20);
        for (sample, bytes) in samples.iter().zip(expected.chunks_exact(2)) {
            assert_eq!(
                *sample,
                i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.
            );
        }
        assert_eq!(
            super::super::wire::hex(&Sha256::digest(&packet)),
            f["sha256"]
        );
        let f: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/p8au.json")).unwrap();
        let legacy = unhex(f["packet"].as_str().unwrap(), PCM_PACKET).unwrap();
        let (seq, format, legacy_samples) = codec.decode(&legacy, 1, Transport::Ble).unwrap();
        assert_eq!(seq, 0);
        assert!(matches!(format, AudioFormat::Pcm));
        assert_eq!(legacy_samples.len(), samples.len());
    }

    #[test]
    fn adpcm_rejects_invalid_packets_without_poisoning_replay() {
        let f = adpcm_fixture();
        let packet = unhex(f["packet"].as_str().unwrap(), ADPCM_PACKET).unwrap();
        for field in [0, 4, 5, 6, 12, 31, 32, ADPCM_PACKET - 1] {
            let mut codec = fixture_codec();
            let mut bad = packet.clone();
            bad[field] ^= 1;
            assert!(
                codec.decode(&bad, 1, Transport::Ble).is_none(),
                "byte {field}"
            );
            assert!(codec.decode(&packet, 1, Transport::Ble).is_some());
        }
        let mut codec = fixture_codec();
        assert!(codec
            .decode(&packet[..ADPCM_PACKET - 1], 1, Transport::Ble)
            .is_none());
        assert!(codec.decode(&packet, 2, Transport::Ble).is_none());
        let block = unhex(f["vectors"][0]["block"].as_str().unwrap(), ima_adpcm::BLOCK).unwrap();
        let out_of_range = authenticated_packet(&codec, 2, 1 << 32, 1, &block);
        assert!(codec.decode(&out_of_range, 1, Transport::Ble).is_none());
        let mismatched_format = authenticated_packet(&codec, 1, 2, 1, &block);
        assert!(codec
            .decode(&mismatched_format, 1, Transport::Ble)
            .is_none());
        let zero_segment = authenticated_packet(&codec, 2, 3, 0, &block);
        assert!(codec.decode(&zero_segment, 0, Transport::Ble).is_none());

        for (seq, offset, value) in [(9, 2, 89), (10, 3, 1), (11, ima_adpcm::BLOCK - 1, 0x10)] {
            let mut codec = fixture_codec();
            let mut malformed = block.clone();
            malformed[offset] = value;
            let bad = authenticated_packet(&codec, 2, seq, 1, &malformed);
            assert!(codec.decode(&bad, 1, Transport::Ble).is_none());
            // Probe replay mutation directly after an authenticated malformed packet.
            assert!(codec.replay.accept(seq));
            assert!(codec.decode(&packet, 1, Transport::Ble).is_some());
        }
        assert!(codec.decode(&packet, 1, Transport::Ble).is_some());
        assert!(codec.decode(&packet, 1, Transport::Ble).is_none());
    }

    #[test]
    fn replay_is_shared_by_both_ble_formats_and_segments() {
        let mut codec = fixture_codec();
        let f = adpcm_fixture();
        let packet = unhex(f["packet"].as_str().unwrap(), ADPCM_PACKET).unwrap();
        assert!(codec.decode(&packet, 1, Transport::Ble).is_some());
        // Simulate already-consumed sequence in a receiver-only test. Never
        // generate two ciphertexts with the same nonce and test key.
        let mut receiver = fixture_codec();
        assert!(receiver.replay.accept(1));
        assert!(receiver.decode(&packet, 1, Transport::Ble).is_none());
        let pcm = authenticated_packet(&codec, 1, 2, 2, &[0; PCM]);
        assert!(codec.decode(&pcm, 2, Transport::Ble).is_some());
        // A valid already-consumed ADPCM packet is still stale across formats and segments.
        assert!(codec.decode(&packet, 1, Transport::Ble).is_none());
        let block = unhex(f["vectors"][0]["block"].as_str().unwrap(), ima_adpcm::BLOCK).unwrap();
        let next = authenticated_packet(&codec, 2, 4, 2, &block);
        assert!(codec.decode(&next, 2, Transport::Ble).is_some());
    }

    #[test]
    fn segment_metrics_distinguish_reordering_from_a_remaining_hole() {
        let at = Instant::now();
        let mut bridge = Bridge {
            status: "Ready".into(),
            ..Bridge::default()
        };
        bridge.permission("synthetic", 1, true, at, Some(9));
        // Opt-in is process-wide, so construct a sample directly for the counters.
        let mut stats = BleSegmentStats {
            generation: 9,
            segment: 1,
            opened: at,
            closed: None,
            first_frame: None,
            last_frame: None,
            first_playout: None,
            range: None,
            authenticated: [0; 2],
            decode_drops: 0,
            reordered: 0,
            late: 0,
            underruns: 0,
            lock_misses: 0,
        };
        stats.record(10, AudioFormat::Adpcm, false);
        stats.record(13, AudioFormat::Adpcm, false);
        stats.record(11, AudioFormat::Pcm, true);
        assert_eq!(stats.range, Some((10, 13)));
        assert_eq!(stats.authenticated, [1, 2]);
        assert_eq!((stats.reordered, stats.late), (1, 1));
        bridge.ble_segment = Some(stats);
        bridge.close();
        assert!(bridge.ble_segment.is_none());
        assert!(bridge.ble_completed.unwrap().closed.is_some());
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "Opens actual Windows CABLE playback with silence; requires installed driver and unlocked workstation"]
    fn real_windows_bridge_probe() {
        let stop = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(Mutex::new(Bridge::default()));
        super::super::workstation::start(stop.clone());
        start(bridge.clone(), stop.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            thread::sleep(Duration::from_millis(50));
            let b = bridge.lock().unwrap();
            if b.ready() && super::super::workstation::ready() {
                break;
            }
            if Instant::now() >= deadline {
                let status = b.status.clone();
                stop.store(true, Ordering::SeqCst);
                panic!(
                    "bridge={status}, workstation={}",
                    super::super::workstation::ready()
                );
            }
        }
        stop.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(100));
        println!("PASS: actual CABLE Input playback callback at 48kHz, CABLE Output enumerated, Windows session listener and input desktop ready. Gate stayed closed; no microphone captured.");
    }
    #[test]
    fn gate_clears_driver_pending_samples_and_limiter_stays_bounded() {
        let mut b = Bridge::default();
        b.status = "Ready".into();
        b.gate = true;
        for i in 0..4 {
            b.queue.insert(i, [1.; 320]);
        }
        for _ in 0..960 {
            assert!(b.next().abs() <= 0.94);
        }
        b.close();
        assert_eq!(b.next(), 0.);
        assert!(b.queue.is_empty());
        assert!(b.samples.is_empty());
    }
}
