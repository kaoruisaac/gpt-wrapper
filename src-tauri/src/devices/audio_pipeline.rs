//! Explicit, one-shot PCM diagnostics. Never enabled by metadata diagnostics.
//! Each ring has exactly one producer and one consumer. Sample slots are atomic
//! too: no unsafe aliasing, mutex, allocation, logging or I/O in either callback.
#[cfg(target_os = "macos")]
use cpal::traits::{DeviceTrait, StreamTrait};
use serde_json::{json, Value};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
const SLOTS: usize = 64;
const BLOCK: usize = 8192;
const SAMPLE_LIMIT: usize = 4_000_000;
const EVENT_LIMIT: usize = 8192;
const SEQUENCES: u64 = 1500;
const LIMIT: Duration = Duration::from_secs(30);
// 0 ready, 1 active, 2 complete. A session never returns to ready.
struct Slot {
    len: AtomicUsize,
    time: AtomicU64,
    seq: AtomicU64,
    flags: AtomicU64,
    offset: AtomicU64,
    data: Box<[AtomicU32]>,
}
struct Ring {
    slots: Box<[Slot]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped_blocks: AtomicU64,
    dropped_samples: AtomicU64,
    high_water: AtomicUsize,
    attempted_samples: AtomicU64,
    flag_blocks: [AtomicU64; 3],
    flag_samples: [AtomicU64; 3],
}
impl Ring {
    fn new() -> Self {
        Self {
            slots: (0..SLOTS)
                .map(|_| Slot {
                    len: AtomicUsize::new(0),
                    time: AtomicU64::new(0),
                    seq: AtomicU64::new(0),
                    flags: AtomicU64::new(0),
                    offset: AtomicU64::new(0),
                    data: (0..BLOCK).map(|_| AtomicU32::new(0)).collect(),
                })
                .collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped_blocks: AtomicU64::new(0),
            dropped_samples: AtomicU64::new(0),
            high_water: AtomicUsize::new(0),
            attempted_samples: AtomicU64::new(0),
            flag_blocks: std::array::from_fn(|_| AtomicU64::new(0)),
            flag_samples: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
    fn push(&self, len: usize, time: u64, seq: u64, flags: u64, sample: impl Fn(usize) -> f32) {
        for bit in 0..3 {
            if flags & (1 << bit) != 0 {
                self.flag_blocks[bit].fetch_add(1, Ordering::Relaxed);
                self.flag_samples[bit].fetch_add(len as u64, Ordering::Relaxed);
            }
        }
        let offset = self
            .attempted_samples
            .fetch_add(len as u64, Ordering::Relaxed);
        let head = self.head.load(Ordering::Relaxed);
        let used = head.wrapping_sub(self.tail.load(Ordering::Acquire));
        if used >= SLOTS || len > BLOCK {
            self.dropped_blocks.fetch_add(1, Ordering::Relaxed);
            self.dropped_samples
                .fetch_add(len as u64, Ordering::Relaxed);
            return;
        }
        let slot = &self.slots[head % SLOTS];
        for i in 0..len {
            slot.data[i].store(sample(i).to_bits(), Ordering::Relaxed);
        }
        slot.len.store(len, Ordering::Relaxed);
        slot.time.store(time, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Relaxed);
        slot.flags.store(flags, Ordering::Relaxed);
        slot.offset.store(offset, Ordering::Relaxed);
        self.high_water.fetch_max(used + 1, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }
    fn drain(&self, stage: &mut Stage) {
        let mut tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        while tail != head {
            let s = &self.slots[tail % SLOTS];
            let len = s.len.load(Ordering::Relaxed);
            if stage.samples.len() + len <= SAMPLE_LIMIT && stage.events.len() < EVENT_LIMIT {
                let offset = stage.samples.len();
                stage.samples.extend(
                    s.data[..len]
                        .iter()
                        .map(|v| f32::from_bits(v.load(Ordering::Relaxed))),
                );
                stage.events.push(json!({"timeUs": s.time.load(Ordering::Relaxed), "sampleOffset": offset, "attemptedStreamSampleOffset": s.offset.load(Ordering::Relaxed),
                    "samples": len, "sequence": s.seq.load(Ordering::Relaxed), "flags": s.flags.load(Ordering::Relaxed)}));
            } else {
                stage.discarded += len as u64;
            }
            tail = tail.wrapping_add(1);
            self.tail.store(tail, Ordering::Release);
        }
    }
    fn stats(&self) -> Value {
        json!({"overflowBlocks": self.dropped_blocks.load(Ordering::Relaxed),
        "overflowSamples": self.dropped_samples.load(Ordering::Relaxed), "highWaterBlocks": self.high_water.load(Ordering::Relaxed), "attemptedSamples": self.attempted_samples.load(Ordering::Relaxed)})
    }
}
#[derive(Default)]
struct Stage {
    samples: Vec<f32>,
    events: Vec<Value>,
    discarded: u64,
}
#[derive(Default)]
struct Output {
    rate: u32,
    channels: u16,
    format: String,
    uid: Option<String>,
    name: Option<String>,
    generation: Option<u64>,
}
pub(super) struct Session {
    origin: Instant,
    state: AtomicUsize,
    start_us: AtomicU64,
    end_us: AtomicU64,
    control_until_us: AtomicU64,
    reason: AtomicUsize,
    segment: AtomicU32,
    transport: AtomicUsize,
    epoch: AtomicU64,
    writers: AtomicUsize,
    pub rejected: AtomicU64,
    pub resets: AtomicU64,
    pub underruns: AtomicU64,
    pub queue_high: AtomicUsize,
    a: Ring,
    b: Ring,
    c: Ring,
    output: Mutex<Output>,
    #[cfg(target_os = "macos")]
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}
impl Session {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
            state: AtomicUsize::new(0),
            start_us: AtomicU64::new(0),
            end_us: AtomicU64::new(0),
            control_until_us: AtomicU64::new(0),
            reason: AtomicUsize::new(0),
            segment: AtomicU32::new(0),
            transport: AtomicUsize::new(0),
            epoch: AtomicU64::new(0),
            writers: AtomicUsize::new(0),
            rejected: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            queue_high: AtomicUsize::new(0),
            a: Ring::new(),
            b: Ring::new(),
            c: Ring::new(),
            output: Mutex::new(Output::default()),
            #[cfg(target_os = "macos")]
            worker: Mutex::new(None),
        })
    }
    fn us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }
    pub fn active(&self) -> bool {
        self.state.load(Ordering::Acquire) == 1
    }
    pub fn begin(&self, segment: u32, ble: bool, seen: Instant) {
        let until = self.us() + 2_000_000u64.saturating_sub(seen.elapsed().as_micros() as u64);
        if self.active() {
            self.control_until_us.store(until, Ordering::Relaxed);
            return;
        }
        if segment == 0
            || self
                .state
                .compare_exchange(0, 3, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        self.control_until_us.store(until, Ordering::Relaxed);
        self.segment.store(segment, Ordering::Relaxed);
        self.transport.store(usize::from(ble), Ordering::Relaxed);
        self.epoch
            .store(super::workstation::generation(), Ordering::Relaxed);
        self.start_us.store(self.us(), Ordering::Relaxed);
        self.state.store(1, Ordering::Release);
    }
    // May also be called by the worker/input error callback; only one finish wins.
    pub fn finish(&self, reason: usize) {
        if self
            .state
            .compare_exchange(1, 3, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.end_us.store(self.us(), Ordering::Relaxed);
            self.reason.store(reason, Ordering::Relaxed);
            self.state.store(2, Ordering::Release);
        }
    }
    fn eligible(&self) -> bool {
        self.active()
            && self.us() < self.control_until_us.load(Ordering::Relaxed)
            && self
                .us()
                .saturating_sub(self.start_us.load(Ordering::Relaxed))
                < LIMIT.as_micros() as u64
            && self.epoch.load(Ordering::Relaxed) == super::workstation::generation()
            && super::workstation::ready()
    }
    fn capture_to(
        &self,
        ring: &Ring,
        len: usize,
        seq: u64,
        flags: u64,
        sample: impl Fn(usize) -> f32,
    ) {
        self.writers.fetch_add(1, Ordering::AcqRel);
        if self.eligible() {
            ring.push(len, self.us(), seq, flags, sample);
        }
        self.writers.fetch_sub(1, Ordering::Release);
    }
    pub fn decoded(&self, seq: u64, pcm: &[f32; 320], adpcm: bool, late: bool) {
        self.capture_to(
            &self.a,
            320,
            seq,
            u64::from(adpcm) | (u64::from(late) << 1),
            |i| pcm[i],
        );
    }
    /// Invoked after conversion, including the output's zero-fill/lock-miss branch.
    pub fn rendered<T: cpal::Sample>(&self, out: &[T], flags: u64)
    where
        f32: cpal::FromSample<T>,
    {
        self.capture_to(&self.b, out.len(), 0, flags, |i| out[i].to_sample::<f32>());
    }
    #[cfg(any(windows, test))]
    pub fn output(
        &self,
        rate: u32,
        channels: u16,
        format: String,
        uid: Option<String>,
        name: Option<String>,
    ) {
        self.output_generation(rate, channels, format, uid, name, None);
    }

    pub fn output_generation(
        &self,
        rate: u32,
        channels: u16,
        format: String,
        uid: Option<String>,
        name: Option<String>,
        generation: Option<u64>,
    ) {
        if self.state.load(Ordering::Acquire) != 0 {
            return;
        }
        if let Ok(mut o) = self.output.lock() {
            *o = Output {
                rate,
                channels,
                format,
                uid,
                name,
                generation,
            };
        }
    }
    #[cfg(target_os = "macos")]
    pub fn join_worker(&self) {
        if let Some(worker) = self.worker.lock().ok().and_then(|mut worker| worker.take()) {
            if worker.join().is_err() {
                eprintln!("[audio-pipeline] diagnostic worker panicked during shutdown");
            }
        }
    }
}
fn private_dir(base: PathBuf) -> io::Result<PathBuf> {
    // Refuse symlink parents and require an existing local operator-selected parent.
    if !fs::symlink_metadata(&base)?.is_dir() {
        return Err(io::Error::other(
            "output parent must be an existing directory",
        ));
    }
    let path = base.join(format!("audio-{}", uuid::Uuid::new_v4()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&path)?;
    Ok(path)
}
fn file(path: &std::path::Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
fn wav(path: &std::path::Path, samples: &[f32], rate: u32, channels: u16) -> io::Result<()> {
    let mut f = BufWriter::new(file(path)?);
    let bytes = (samples.len() * 4) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(48 + bytes).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?;
    f.write_all(&channels.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * channels as u32 * 4).to_le_bytes())?;
    f.write_all(&(channels * 4).to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"fact")?;
    f.write_all(&4u32.to_le_bytes())?;
    f.write_all(&((samples.len() / channels as usize) as u32).to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&bytes.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()?;
    Ok(())
}
fn analysis(samples: &[f32], rate: u32, channels: u16) -> Value {
    let mut peak = 0f32;
    let mut squares = 0f64;
    let mut clipped = 0;
    let mut zeros = 0;
    let mut zero_runs = 0;
    let mut jumps = 0;
    let mut nonfinite = 0;
    for (i, &v) in samples.iter().enumerate() {
        if !v.is_finite() {
            nonfinite += 1;
            continue;
        }
        peak = peak.max(v.abs());
        squares += (v as f64).powi(2);
        clipped += usize::from(v.abs() >= 0.999);
        zeros += usize::from(v == 0.);
        zero_runs +=
            usize::from(v == 0. && (i < channels as usize || samples[i - channels as usize] != 0.));
        jumps +=
            usize::from(i >= channels as usize && (v - samples[i - channels as usize]).abs() > 0.5);
    }
    json!({"samples": samples.len(), "frames": samples.len() / channels as usize,
        "durationSeconds": samples.len() as f64 / channels as f64 / rate as f64,
        "peak": peak, "rms": (squares / (samples.len() - nonfinite).max(1) as f64).sqrt(),
        "nonfiniteSamples":nonfinite,"clippedSamples": clipped, "zeroSamples": zeros, "zeroRunsPerChannel": zero_runs,
        "adjacentJumpsOver0_5": jumps, "zeroSecondsChannelAverage": zeros as f64 / rate as f64 / channels as f64})
}
/// Reconstruct only the observed bounded sequence range. Leading/trailing loss is unknown.
fn reconstruct(a: &Stage) -> (Vec<f32>, Value) {
    let mut frames: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
    let mut duplicates = 0;
    let mut reordered = 0;
    let mut late = 0;
    let mut bounded = 0;
    let mut high = 0;
    let mut anchor = None;
    for e in &a.events {
        let seq = e["sequence"].as_u64().unwrap();
        let first = *anchor.get_or_insert(seq);
        let span_too_large = frames
            .first_key_value()
            .zip(frames.last_key_value())
            .is_some_and(|((&lo, _), (&hi, _))| hi.max(seq) - lo.min(seq) >= SEQUENCES);
        if seq.abs_diff(first) >= SEQUENCES || span_too_large {
            bounded += 1;
            continue;
        }
        reordered += usize::from(seq < high);
        high = high.max(seq);
        late += usize::from(e["flags"].as_u64().unwrap() & 2 != 0);
        let offset = e["sampleOffset"].as_u64().unwrap() as usize;
        if frames.contains_key(&seq) {
            duplicates += 1;
        } else {
            frames.insert(seq, offset);
        }
    }
    let mut out = Vec::new();
    let mut gaps = Vec::new();
    if let (Some((&lo, _)), Some((&hi, _))) = (frames.first_key_value(), frames.last_key_value()) {
        // A later reordered frame cannot make the full reconstruction exceed 30 seconds.
        let hi = hi.min(lo + SEQUENCES - 1);
        let mut gap_start = None;
        for seq in lo..=hi {
            if let Some(&offset) = frames.get(&seq) {
                if let Some(start) = gap_start.take() {
                    gaps.push(json!({"firstSequence": start, "lastSequence": seq - 1, "sampleOffset": (start-lo)*320, "samples": (seq-start)*320}));
                }
                out.extend_from_slice(&a.samples[offset..offset + 320]);
            } else {
                gap_start.get_or_insert(seq);
                out.extend_from_slice(&[0.; 320]);
            }
        }
        if let Some(start) = gap_start {
            gaps.push(json!({"firstSequence": start, "lastSequence": hi, "sampleOffset": (start-lo)*320, "samples": (hi-start+1)*320}));
        }
    }
    let info = json!({"firstSequence": frames.first_key_value().map(|(&s,_)|s), "lastSequence": frames.last_key_value().map(|(&s,_)|s),
        "acceptedPackets": a.events.len(), "receivedUniquePackets": frames.len(), "duplicatesAfterAcceptance": duplicates,
        "reordered": reordered, "playoutLate": late, "missingPackets":gaps.iter().map(|g|g["samples"].as_u64().unwrap()/320).sum::<u64>(), "sequenceBoundExcluded": bounded, "gapRanges": gaps,
        "leadingTrailingLoss": "unavailable", "duplicateReplayRejected": "included in rejected; not separately authenticated"});
    (out, info)
}

pub(super) fn launch(stop: Arc<std::sync::atomic::AtomicBool>) -> Option<Arc<Session>> {
    let mode = std::env::var("GPTW_AUDIO_PIPELINE").ok()?;
    launch_configured(
        stop,
        &mode,
        std::env::var_os("GPTW_AUDIO_PIPELINE_DIR").map(PathBuf::from),
    )
}
fn launch_configured(
    stop: Arc<std::sync::atomic::AtomicBool>,
    mode: &str,
    parent: Option<PathBuf>,
) -> Option<Arc<Session>> {
    if !matches!(mode, "ab" | "abc") {
        eprintln!("[audio-pipeline] disabled: mode must be ab or abc");
        return None;
    }
    let parent = match parent {
        Some(p) => p,
        None => {
            eprintln!("[audio-pipeline] disabled: GPTW_AUDIO_PIPELINE_DIR required");
            return None;
        }
    };
    let path = match private_dir(parent) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[audio-pipeline] disabled: {e}");
            return None;
        }
    };
    let mode = mode.to_string();
    let session = Session::new();
    let s = session.clone();
    if let Err(e) = file(&path.join("READY.json")).and_then(|f| serde_json::to_writer_pretty(f, &json!({"mode":mode,"state":"ready","missingManifestMeans":"incomplete or process terminated before finalization"})).map_err(io::Error::other)) {
        eprintln!("[audio-pipeline] disabled: ready marker failed: {e}"); return None;
    }
    eprintln!(
        "[audio-pipeline] READY next eligible PTT; mode={mode}; output={}",
        path.display()
    );
    let worker_thread = thread::spawn(move || {
        if let Err(e) = worker(&s, stop, &mode, &path) {
            eprintln!(
                "[audio-pipeline] FAILED output={} error={e}",
                path.display()
            );
            // Failure must not leave the last ring blocks retained indefinitely.
            for ring in [&s.a, &s.b, &s.c] {
                for slot in &ring.slots {
                    for sample in &slot.data {
                        sample.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
    });
    #[cfg(target_os = "macos")]
    if let Ok(mut worker) = session.worker.lock() {
        *worker = Some(worker_thread);
    }
    #[cfg(not(target_os = "macos"))]
    drop(worker_thread);
    Some(session)
}
fn worker(
    s: &Arc<Session>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    mode: &str,
    path: &std::path::Path,
) -> io::Result<()> {
    let mut a = Stage::default();
    let mut b = Stage::default();
    let mut c = Stage::default();
    #[cfg(target_os = "macos")]
    let mut input = None;
    let mut c_info = json!({"status": "unavailable", "reason": if mode == "ab" {"ab_only"} else {"not_started"}});
    let mut attempted = false;
    loop {
        if s.active() && !attempted {
            attempted = true;
            eprintln!(
                "[audio-pipeline] ACTIVE segment={}",
                s.segment.load(Ordering::Relaxed)
            );
            if mode == "abc" {
                #[cfg(target_os = "macos")]
                match capture(s.clone()) {
                    Ok((stream, info)) => {
                        c_info = info;
                        if c_info["status"] != "available" {
                            retire_input(stream, &mut c_info);
                        } else {
                            input = Some(stream);
                        }
                    }
                    Err(reason) => {
                        c_info = json!({"status": "unavailable", "reason": reason});
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    c_info = json!({"status": "unavailable", "reason": "C is macOS only"});
                }
            }
        }
        #[cfg(target_os = "macos")]
        if input
            .as_ref()
            .is_some_and(|capture| capture.failed.load(Ordering::Acquire))
        {
            s.finish(5);
        }
        s.a.drain(&mut a);
        s.b.drain(&mut b);
        s.c.drain(&mut c);
        if s.active() && !s.eligible() {
            s.finish(
                if s.us().saturating_sub(s.start_us.load(Ordering::Relaxed))
                    >= LIMIT.as_micros() as u64
                {
                    2
                } else {
                    6
                },
            );
        }
        if stop.load(Ordering::SeqCst) {
            if s.active() {
                s.finish(3);
            } else if s.state.load(Ordering::Acquire) == 0 {
                if s.state
                    .compare_exchange(0, 3, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    s.reason.store(3, Ordering::Relaxed);
                    s.state.store(2, Ordering::Release);
                }
            }
        }
        // Arming expires too: no forgotten indefinite recording authorization.
        if s.state.load(Ordering::Acquire) == 0 && s.origin.elapsed() >= Duration::from_secs(120) {
            if s.state
                .compare_exchange(0, 3, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                s.reason.store(4, Ordering::Relaxed);
                s.state.store(2, Ordering::Release);
            }
        }
        if s.state.load(Ordering::Acquire) == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    #[cfg(target_os = "macos")]
    if let Some(stream) = input {
        retire_input(stream, &mut c_info);
    }
    // Quiesce callbacks already in flight, then drain published blocks. No rearm.
    let deadline = Instant::now() + Duration::from_millis(500);
    while s.writers.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    let quiesced = s.writers.load(Ordering::Acquire) == 0;
    s.a.drain(&mut a);
    s.b.drain(&mut b);
    s.c.drain(&mut c);
    if s.reason.load(Ordering::Relaxed) == 5 {
        if c_info.get("sampleRate").is_some() {
            c_info["status"] = json!("error");
        }
        if c_info["nativeStop"]["status"] != "failed" {
            c_info["reason"] = json!("native_input_callback_error");
        }
    }
    let (decoded, sequence) = reconstruct(&a);
    for packet in &mut a.events {
        let seq = packet["sequence"].as_u64().unwrap();
        packet["receivedSampleOffset"] = packet["sampleOffset"].take();
        packet["sampleOffset"] = sequence["firstSequence"]
            .as_u64()
            .zip(sequence["lastSequence"].as_u64())
            .filter(|(lo, hi)| seq >= *lo && seq <= *hi)
            .map(|(lo, _)| json!((seq - lo) * 320))
            .unwrap_or(Value::Null);
    }
    let o = s
        .output
        .lock()
        .map_err(|_| io::Error::other("output metadata poisoned"))?;
    let rate = o.rate.max(1);
    let channels = o.channels.max(1);
    wav(&path.join("A_decoded.wav"), &decoded, 16000, 1)?;
    if o.rate != 0 && o.channels != 0 {
        wav(&path.join("B_rendered.wav"), &b.samples, rate, channels)?;
    }
    if c_info["status"] == "available" || c_info["status"] == "error" {
        wav(
            &path.join("C_blackhole_capture.wav"),
            &c.samples,
            c_info["sampleRate"].as_u64().unwrap() as u32,
            c_info["channels"].as_u64().unwrap() as u16,
        )?;
        c_info["analysis"] = analysis(
            &c.samples,
            c_info["sampleRate"].as_u64().unwrap() as u32,
            c_info["channels"].as_u64().unwrap() as u16,
        );
    }
    let complete = |r: &Ring, stage: &Stage| {
        quiesced
            && r.dropped_blocks.load(Ordering::Relaxed) == 0
            && stage.discarded == 0
            && !stage.events.is_empty()
    };
    let manifest = json!({"schemaVersion": 1, "captureQuiesced":quiesced, "buildVersion": env!("CARGO_PKG_VERSION"), "gitRevision": option_env!("GPTW_DIAGNOSTIC_BUILD_REVISION"),
        "os": std::env::consts::OS, "firmwareRevision":"unavailable", "sessionId": path.file_name().unwrap().to_string_lossy(), "segment": s.segment.load(Ordering::Relaxed),
        "transport": if s.segment.load(Ordering::Relaxed) == 0 {"unavailable"} else if s.transport.load(Ordering::Relaxed) == 1 {"ble"} else {"wifi"},
        "clock": "Instant monotonic microseconds relative to session ready; timestamps are host tap times (B after rendering, C at receipt), not hardware presentation timestamps",
        "relativeDurations": relative_durations(&decoded, &b.samples, rate, channels, &c, &c_info),
        "pttStartUs": s.start_us.load(Ordering::Relaxed), "pttEndUs": s.end_us.load(Ordering::Relaxed),
        "termination": match s.reason.load(Ordering::Relaxed) {1 => "bridge_closed_or_gate_revoked", 2 => "duration_limit", 3 => "worker_stopped", 4 => "arming_expired", 5 => "native_input_callback_error", 6 => "workstation_or_control_freshness_revoked", 7 => "output_generation_retired", _ => "unknown"},
        "limits": {"durationSeconds":30,"armingSeconds":120,"ringBlocks":SLOTS,"blockSamples":BLOCK,"stageSampleLimit":SAMPLE_LIMIT,"stageEventLimit":EVENT_LIMIT},
        "A": {"sampleRate":16000,"channels":1,"sourceFormat":"authenticated decoded normalized f32 from PCM16 or IMA ADPCM", "wavFormat":"IEEE float32", "analysis":analysis(&decoded,16000,1),"sequence":sequence,"queue":s.a.stats(),"discardedSamples":a.discarded,"complete":complete(&s.a,&a) && sequence["sequenceBoundExcluded"] == 0,"packets":a.events},
        "B": {"sampleRate":if o.rate == 0 {None} else {Some(rate)},"channels":if o.channels == 0 {None} else {Some(channels)},"sourceFormat":o.format,"wavFormat":"IEEE float32 normalized after actual output conversion", "deviceUid":o.uid,"deviceName":o.name,"streamGeneration":o.generation,"analysis":analysis(&b.samples,rate,channels),"queue":s.b.stats(),"discardedSamples":b.discarded,"complete":complete(&s.b,&b),"blocks":b.events},
        "C": {"capture":c_info,"queue":s.c.stats(),"discardedSamples":c.discarded,"complete":c_info["status"] == "available" && complete(&s.c,&c),"blocks":c.events},
        "segmentCounters": {"decodeOrReplayRejected":s.rejected.load(Ordering::Relaxed),"jitterResets":s.resets.load(Ordering::Relaxed),"underrunPackets":s.underruns.load(Ordering::Relaxed),"renderedBlocks": block_counts(&s.b,rate,channels),"jitterQueueHighWaterPackets":s.queue_high.load(Ordering::Relaxed),"transportInboxDrops":"unavailable per segment; existing rx_stats retained"},
        "blockFlags": {"A":"bit0 ADPCM (otherwise PCM16), bit1 late", "B":"bit0 lock miss, bit1 startup buffering, bit2 production gate/stale silence; underruns counted separately"},
        "limitations": ["A gaps are reconstructed zeros between observed sequences only; overflow can resemble loss; upstream inbox and replay losses cannot be isolated", "B/C overflow omits samples; use block offsets/times, never infer packet loss from relative duration alone", "C starts asynchronously after PTT; added input stream may change CoreAudio behavior; compare AB-only", "Gate close/cancel or stream retirement ends capture; no unrelated post-close tail retained", "No hardware clock alignment or automatic root cause claim"]});
    let mut manifest_file = BufWriter::new(file(&path.join("manifest.json"))?);
    serde_json::to_writer_pretty(&mut manifest_file, &manifest)?;
    manifest_file.flush()?;
    let mut summary = file(&path.join("analysis.txt"))?;
    writeln!(summary, "Audio pipeline diagnostic: {}\nA: {}\nB: {}\nC: {}\nCompare sequence gaps, B lock-miss/startup flags and underruns before listening. Jumps >0.5 are a heuristic, not proof of distortion. C timing/length differences are not packet-loss evidence. See manifest limitations and completeness flags.", manifest["termination"], manifest["A"]["analysis"], manifest["B"]["analysis"], manifest["C"]["capture"])?;
    // Clear retained ring PCM once the one-shot worker has finalized.
    for ring in [&s.a, &s.b, &s.c] {
        for slot in &ring.slots {
            for sample in &slot.data {
                sample.store(0, Ordering::Relaxed);
            }
        }
    }
    serde_json::to_writer_pretty(
        file(&path.join("COMPLETE.json"))?,
        &json!({"state":"complete","meaning":"export finalized; consult per-stage completeness and termination in manifest"}),
    )?;
    eprintln!("[audio-pipeline] COMPLETE output={}", path.display());
    Ok(())
}

fn relative_durations(
    a: &[f32],
    b: &[f32],
    rate: u32,
    channels: u16,
    c: &Stage,
    info: &Value,
) -> Value {
    let a_seconds = a.len() as f64 / 16000.;
    let b_seconds = b.len() as f64 / rate as f64 / channels as f64;
    let c_seconds = info["sampleRate"]
        .as_u64()
        .zip(info["channels"].as_u64())
        .map(|(r, ch)| c.samples.len() as f64 / r as f64 / ch as f64);
    json!({"B_over_A": if a_seconds > 0. {Some(b_seconds/a_seconds)} else {None},
        "C_over_B":c_seconds.filter(|_|b_seconds>0.).map(|v|v/b_seconds),
        "meaning":"retained WAV durations only; startup, async C setup, source reconstruction and dropped diagnostic blocks affect ratios"})
}

#[cfg(any(target_os = "macos", test))]
fn capture_uid_matches(requested: Option<&str>, output: &str) -> bool {
    output.starts_with("BlackHole") && requested == Some(output)
}
fn block_counts(ring: &Ring, rate: u32, channels: u16) -> Value {
    let misses = ring.flag_blocks[0].load(Ordering::Relaxed);
    let miss_samples = ring.flag_samples[0].load(Ordering::Relaxed);
    json!({"callbackLockMisses":misses,"lockMissSamples":miss_samples,"lockMissSilenceSeconds":miss_samples as f64 / rate as f64 / channels as f64,
        "startupBufferingBlocks":ring.flag_blocks[1].load(Ordering::Relaxed),"gateOrStaleSilenceBlocks":ring.flag_blocks[2].load(Ordering::Relaxed),
        "classification":"counts include dropped diagnostic blocks; startup/gate flags describe block entry; underrun count is separate; zero-run metrics are observed samples"})
}

#[cfg(target_os = "macos")]
struct InputCapture {
    stream: cpal::Stream,
    enabled: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}

#[cfg(target_os = "macos")]
fn retire_input(input: InputCapture, info: &mut Value) {
    use super::audio::{stop_and_release, RETIRE_ATTEMPTS, RETIRE_INTERVAL};

    input.enabled.store(false, Ordering::Release);
    for attempt in 1..=RETIRE_ATTEMPTS {
        match stop_and_release(&input.stream) {
            Ok(()) => {
                info["nativeStop"] = json!({"status":"paused_and_disposed","attempts":attempt});
                return;
            }
            Err((operation, error)) => {
                info["nativeStop"] = json!({"status":"failed","operation":operation,"error":error,"attempts":attempt});
                if attempt < RETIRE_ATTEMPTS {
                    thread::sleep(RETIRE_INTERVAL);
                }
            }
        }
    }
    info["reason"] = json!("native_input_retire_failed_restart_required");
    if info["status"] == "available" {
        info["status"] = json!("error");
    }
    eprintln!("[audio-pipeline] input native retirement failed; restart required");
    // One diagnostic input per process. Preserve callback memory if disposal
    // cannot be confirmed, with its PCM gate disabled permanently.
    std::mem::forget(input);
}

#[cfg(target_os = "macos")]
fn capture(s: Arc<Session>) -> Result<(InputCapture, Value), String> {
    let (uid, name) = {
        let o = s.output.lock().map_err(|_| "output metadata")?;
        (
            o.uid.clone().ok_or("output UID unavailable")?,
            o.name.clone().ok_or("output name unavailable")?,
        )
    };
    if !capture_uid_matches(
        std::env::var("GPTW_AUDIO_PIPELINE_CAPTURE_UID")
            .ok()
            .as_deref(),
        &uid,
    ) {
        return Err("explicit capture UID must match actual selected output UID".into());
    }
    let host = cpal::default_host();
    let endpoint = super::macos_audio::select(&host).map_err(str::to_string)?;
    if endpoint.identity.as_deref() != Some(&uid)
        || endpoint.capture_label.as_deref() != Some(&name)
    {
        return Err("endpoint changed".into());
    }
    let native = endpoint
        .device
        .default_input_config()
        .map_err(|e| format!("native input config: {e}"))?;
    let format = native.sample_format();
    let config = native.config();
    if config.channels == 0 || config.channels > 8 || config.sample_rate.0 > 96000 {
        return Err("native input exceeds diagnostic bounds (8ch/96kHz)".into());
    }
    fn build<T: cpal::SizedSample>(
        d: &cpal::Device,
        cfg: &cpal::StreamConfig,
        s: Arc<Session>,
    ) -> Result<InputCapture, String>
    where
        f32: cpal::FromSample<T>,
    {
        let enabled = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let capture_enabled = enabled.clone();
        let error = failed.clone();
        let stream = d
            .build_input_stream(
                cfg,
                move |data: &[T], _| {
                    if capture_enabled.load(Ordering::Acquire) {
                        s.capture_to(&s.c, data.len(), 0, 0, |i| data[i].to_sample::<f32>());
                    }
                },
                move |_| error.store(true, Ordering::Release),
                None,
            )
            .map_err(|e| format!("BlackHole input open/permission: {e}"))?;
        Ok(InputCapture {
            stream,
            enabled,
            failed,
        })
    }
    let opened = s.us();
    let input = match format {
        cpal::SampleFormat::F32 => build::<f32>(&endpoint.device, &config, s.clone()),
        cpal::SampleFormat::F64 => build::<f64>(&endpoint.device, &config, s.clone()),
        cpal::SampleFormat::I16 => build::<i16>(&endpoint.device, &config, s.clone()),
        cpal::SampleFormat::I32 => build::<i32>(&endpoint.device, &config, s.clone()),
        cpal::SampleFormat::U16 => build::<u16>(&endpoint.device, &config, s.clone()),
        _ => Err("native input sample format unsupported".into()),
    }?;
    if !s.eligible() || !super::macos_audio::still_present(&uid, &name, endpoint.object_id) {
        return Ok((
            input,
            json!({"status":"unavailable","reason":"PTT ended or endpoint changed during input setup"}),
        ));
    }
    if let Err(error) = input.stream.play() {
        return Ok((
            input,
            json!({"status":"unavailable","reason":format!("BlackHole input play/permission: {error}")}),
        ));
    }
    input.enabled.store(true, Ordering::Release);
    Ok((
        input,
        json!({"status":"available","deviceUid":uid,"deviceName":name,"sampleRate":config.sample_rate.0,"channels":config.channels,"sourceFormat":format!("{format:?}"),"wavFormat":"normalized IEEE float32","openStartedUs":opened,"playReturnedUs":s.us()}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parent() -> PathBuf {
        let base = std::env::var_os("GPTW_AUDIO_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("gptw-audio-pipeline-tests"));
        fs::create_dir_all(&base).unwrap();
        base
    }
    #[test]
    fn disabled_configuration_has_no_capture_allocation_files_or_stream() {
        let nonexistent = parent().join(format!("must-not-exist-{}", uuid::Uuid::new_v4()));
        for mode in ["", "0", "1", "metadata", "ABC"] {
            assert!(launch_configured(
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                mode,
                Some(nonexistent.clone())
            )
            .is_none());
            assert!(!nonexistent.exists());
        }
        assert!(launch_configured(
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "abc",
            None
        )
        .is_none());
    }
    #[test]
    fn sequence_reconstruction_orders_duplicates_gaps_and_limits() {
        let ring = Ring::new();
        let mut stage = Stage::default();
        for seq in [10, 13, 11, 11, 999999] {
            ring.push(320, seq * 100, seq, 0, |_| seq as f32 / 100.);
        }
        ring.drain(&mut stage);
        let (pcm, info) = reconstruct(&stage);
        assert_eq!(pcm.len(), 4 * 320);
        assert_eq!(pcm[0], 0.10);
        assert_eq!(pcm[320], 0.11);
        assert!(pcm[640..960].iter().all(|&v| v == 0.));
        assert_eq!(pcm[960], 0.13);
        assert_eq!(info["duplicatesAfterAcceptance"], 1);
        assert_eq!(info["sequenceBoundExcluded"], 1);
        assert_eq!(info["gapRanges"][0]["sampleOffset"], 640);
        assert_eq!(info["gapRanges"][0]["samples"], 320);
    }
    #[test]
    fn ring_overflow_is_bounded_and_offsets_do_not_hide_drops() {
        let ring = Ring::new();
        let mut stage = Stage::default();
        for _ in 0..SLOTS + 2 {
            ring.push(4, 7, 0, 1, |_| 0.);
        }
        assert_eq!(ring.dropped_blocks.load(Ordering::Relaxed), 2);
        assert_eq!(ring.dropped_samples.load(Ordering::Relaxed), 8);
        ring.drain(&mut stage);
        ring.push(4, 8, 0, 0, |_| 0.25);
        ring.drain(&mut stage);
        assert_eq!(
            stage.events.last().unwrap()["attemptedStreamSampleOffset"],
            (SLOTS + 2) * 4
        );
        assert_eq!(stage.samples.len(), (SLOTS + 1) * 4);
        ring.push(BLOCK + 1, 0, 0, 0, |_| panic!("oversize must never read"));
        assert_eq!(ring.dropped_blocks.load(Ordering::Relaxed), 3);
    }
    #[test]
    fn single_producer_consumer_preserves_block_contents() {
        let ring = Arc::new(Ring::new());
        let writer = ring.clone();
        let producer = thread::spawn(move || {
            for seq in 0..500 {
                // Deliberate pressure; overflow is allowed, corrupted publication is not.
                writer.push(32, seq, seq, 0, |_| seq as f32);
            }
        });
        let mut stage = Stage::default();
        while !producer.is_finished() {
            ring.drain(&mut stage);
            thread::yield_now();
        }
        producer.join().unwrap();
        ring.drain(&mut stage);
        for e in &stage.events {
            let offset = e["sampleOffset"].as_u64().unwrap() as usize;
            assert!(stage.samples[offset..offset + 32]
                .iter()
                .all(|&v| v == e["sequence"].as_u64().unwrap() as f32));
        }
        assert_eq!(
            stage.events.len() as u64 + ring.dropped_blocks.load(Ordering::Relaxed),
            500
        );
    }
    #[test]
    fn native_capture_requires_explicit_exact_blackhole_uid() {
        assert!(!capture_uid_matches(None, "BlackHole2ch_UID"));
        assert!(!capture_uid_matches(
            Some("BuiltInMicrophone"),
            "BuiltInMicrophone"
        ));
        assert!(!capture_uid_matches(
            Some("BlackHole16ch_UID"),
            "BlackHole2ch_UID"
        ));
        assert!(capture_uid_matches(
            Some("BlackHole2ch_UID"),
            "BlackHole2ch_UID"
        ));
    }
    #[test]
    fn lifecycle_terminates_once_and_never_captures_stale_segments() {
        let s = Session::new();
        s.begin(0, false, Instant::now());
        assert!(!s.active());
        s.begin(9, true, Instant::now());
        assert!(s.active());
        s.finish(1);
        s.finish(5);
        s.begin(10, false, Instant::now());
        assert_eq!(s.segment.load(Ordering::Relaxed), 9);
        assert_eq!(s.reason.load(Ordering::Relaxed), 1);
        assert!(!s.active());
        s.decoded(99, &[0.5; 320], false, false);
        s.rendered(&[0.5f32; 256], 0);
        assert_eq!(s.a.head.load(Ordering::Relaxed), 0);
        assert_eq!(s.b.head.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn unopened_session_never_accepts_pcm() {
        let s = Session::new();
        s.decoded(0, &[0.5; 320], false, false);
        s.rendered(&[0.5f32; 256], 1);
        assert_eq!(s.a.head.load(Ordering::Relaxed), 0);
        assert_eq!(s.b.head.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn wav_header_float_format_lengths_and_permissions() {
        let dir = private_dir(parent()).unwrap();
        let path = dir.join("fixture.wav");
        wav(&path, &[0., 0.25, -0.25, 1.], 48000, 2).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 56 + 16);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            bytes.len() - 8
        );
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 3);
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(bytes[44..48].try_into().unwrap()), 2);
        assert_eq!(&bytes[48..52], b"data");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn synthetic_end_to_end_export_and_analyzer_with_and_without_faults() {
        for faults in [false, true] {
            let dir = private_dir(parent()).unwrap();
            let s = Session::new();
            s.output(
                48000,
                2,
                "I16".into(),
                Some("synthetic_no_device".into()),
                Some("synthetic_no_stream".into()),
            );
            s.begin(1, false, Instant::now());
            for seq in 10..16u64 {
                let sine = |i: usize| {
                    ((seq as usize * 320 + i) as f32 * std::f32::consts::TAU * 440. / 16000.).sin()
                        * 0.2
                };
                if !faults || seq != 12 {
                    s.a.push(320, 1000 + (seq - 10) * 20000, seq, 0, sine);
                }
                let miss = faults && seq == 13;
                s.b.push(1920, 2000 + (seq - 10) * 20000, 0, u64::from(miss), |i| {
                    if miss {
                        0.
                    } else {
                        sine(i / 6)
                    }
                });
            }
            s.finish(1);
            worker(
                &s,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                "ab",
                &dir,
            )
            .unwrap();
            let m: Value =
                serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(m["schemaVersion"], 1);
            assert_eq!(m["A"]["analysis"]["frames"], 1920);
            assert_eq!(m["B"]["analysis"]["frames"], 5760);
            assert_eq!(
                m["A"]["sequence"]["gapRanges"].as_array().unwrap().len(),
                usize::from(faults)
            );
            assert_eq!(
                m["segmentCounters"]["renderedBlocks"]["callbackLockMisses"],
                u64::from(faults)
            );
            assert_eq!(m["C"]["capture"]["reason"], "ab_only");
            assert!(!dir.join("C_blackhole_capture.wav").exists());
            assert!(m["pttEndUs"].as_u64().unwrap() >= m["pttStartUs"].as_u64().unwrap());
            assert_eq!(m["captureQuiesced"], true);
            assert!(s.b.slots[0]
                .data
                .iter()
                .all(|v| v.load(Ordering::Relaxed) == 0));
        }
    }
    #[test]
    fn overflow_and_empty_capture_are_incomplete_in_manifest() {
        let dir = private_dir(parent()).unwrap();
        let s = Session::new();
        s.output(48000, 2, "F32".into(), None, None);
        s.begin(2, true, Instant::now());
        for _ in 0..SLOTS + 1 {
            s.b.push(32, 1, 0, 1, |_| 0.);
        }
        s.finish(1);
        worker(
            &s,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            "ab",
            &dir,
        )
        .unwrap();
        let m: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m["A"]["complete"], false);
        assert_eq!(m["B"]["complete"], false);
        assert_eq!(m["B"]["queue"]["overflowBlocks"], 1);
        assert_eq!(
            m["segmentCounters"]["renderedBlocks"]["callbackLockMisses"],
            SLOTS + 1
        );
    }
    #[test]
    fn duration_and_arming_expiry_finalize_without_opening_input() {
        for active in [false, true] {
            let dir = private_dir(parent()).unwrap();
            let mut s = Session::new();
            Arc::get_mut(&mut s).unwrap().origin = Instant::now() - Duration::from_secs(121);
            s.output(48000, 2, "F32".into(), None, None);
            if active {
                s.begin(4, false, Instant::now());
                s.start_us.store(0, Ordering::Relaxed);
            }
            // AB never opens an input. ABC while merely armed must not open one either.
            worker(
                &s,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                if active { "ab" } else { "abc" },
                &dir,
            )
            .unwrap();
            let m: Value =
                serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(
                m["termination"],
                if active {
                    "duration_limit"
                } else {
                    "arming_expired"
                }
            );
            assert_eq!(m["C"]["capture"]["status"], "unavailable");
            assert!(!dir.join("C_blackhole_capture.wav").exists());
        }
    }
    #[test]
    fn reconstruction_span_stays_bounded_with_two_sided_reordering() {
        let ring = Ring::new();
        let mut stage = Stage::default();
        for seq in [1000, 0, 2000] {
            ring.push(320, seq, seq, 0, |_| 0.25);
        }
        ring.drain(&mut stage);
        let (pcm, info) = reconstruct(&stage);
        assert!(pcm.len() <= SEQUENCES as usize * 320);
        assert_eq!(info["sequenceBoundExcluded"], 1);
    }
    #[test]
    fn stage_memory_and_event_caps_report_discarded_samples() {
        let r = Ring::new();
        let mut stage = Stage {
            samples: vec![0.; SAMPLE_LIMIT],
            ..Stage::default()
        };
        r.push(320, 1, 1, 0, |_| 0.);
        r.drain(&mut stage);
        assert_eq!(stage.discarded, 320);
        assert!(stage.events.is_empty());
    }
}
