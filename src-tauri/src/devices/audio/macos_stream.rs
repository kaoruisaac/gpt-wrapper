//! Single CoreAudio owner. The worker retires the generation before entering
//! CoreAudio, which may wait for an in-flight callback.
use super::{diagnostics, output_config, render_ready, Bridge, CALLBACK_LOCK_MISSES};
use crate::devices::macos_audio;
use cpal::traits::{DeviceTrait, StreamTrait};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, MutexGuard, TryLockError,
    },
    thread,
    time::{Duration, Instant},
};

const STARTING: u8 = 0;
const ACTIVE: u8 = 1;
const RETIRED: u8 = 2;
const FAILED: u8 = 4;
const NATIVE_PAUSED: u8 = 8;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
pub(crate) const RETIRE_INTERVAL: Duration = Duration::from_millis(250);
pub(crate) const RETIRE_ATTEMPTS: u8 = 3;

#[derive(Default)]
struct StaleCounts {
    data: AtomicU64,
    errors: AtomicU64,
    post_stop_data: AtomicU64,
    post_stop_errors: AtomicU64,
}

pub(super) struct Generation {
    id: u64,
    phase: AtomicU8,
    seen: AtomicBool,
    // Only the zero-fill path needs this lock. It cannot use the Bridge lock
    // because the whole block is a lock miss. Retirement takes both locks,
    // while the callback only try-locks and never nests these two locks.
    miss_fence: Mutex<()>,
    counters: Option<Arc<StaleCounts>>,
    callbacks: AtomicU64,
    frames: AtomicU64,
    block_frames: AtomicU64,
    retired_data: AtomicU64,
    retired_errors: AtomicU64,
}

impl Generation {
    fn new(id: u64, counters: Option<Arc<StaleCounts>>) -> Self {
        Self {
            id,
            phase: AtomicU8::new(STARTING),
            seen: AtomicBool::new(false),
            miss_fence: Mutex::new(()),
            counters,
            callbacks: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            block_frames: AtomicU64::new(0),
            retired_data: AtomicU64::new(0),
            retired_errors: AtomicU64::new(0),
        }
    }

    pub(super) fn active(&self) -> bool {
        self.phase.load(Ordering::Acquire) == ACTIVE
    }

    fn admit_data(&self) -> bool {
        let phase = self.phase.load(Ordering::Acquire);
        if phase & RETIRED != 0 {
            if let Some(c) = &self.counters {
                c.data.fetch_add(1, Ordering::Relaxed);
                self.retired_data.fetch_add(1, Ordering::Relaxed);
                if phase & NATIVE_PAUSED != 0 {
                    c.post_stop_data.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        phase == ACTIVE
    }

    fn report_error(&self) {
        // The signal belongs to this generation only. The worker validates the
        // generation under Bridge before changing readiness, gate or routing.
        let phase = self.phase.fetch_or(FAILED, Ordering::AcqRel);
        if phase & RETIRED != 0 {
            if let Some(c) = &self.counters {
                c.errors.fetch_add(1, Ordering::Relaxed);
                self.retired_errors.fetch_add(1, Ordering::Relaxed);
                if phase & NATIVE_PAUSED != 0 {
                    c.post_stop_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn record(&self, frames: usize) {
        if self.counters.is_some() {
            self.callbacks.fetch_add(1, Ordering::Relaxed);
            self.frames.fetch_add(frames as u64, Ordering::Relaxed);
            self.block_frames.store(frames as u64, Ordering::Relaxed);
        }
    }

    fn current(&self, bridge: &Bridge) -> bool {
        bridge.generation.as_ref().is_some_and(|g| g.id == self.id)
    }

    fn invalidate(&self, bridge: &mut Bridge, reason: &str) {
        let _miss = lock(&self.miss_fence);
        self.phase.fetch_or(RETIRED, Ordering::AcqRel);
        if self.current(bridge) {
            if let Some(pipeline) = &bridge.pipeline {
                pipeline.finish(7);
            }
            bridge.close();
            bridge.generation = None;
            bridge.route_label = None;
            bridge.status = format!("Unavailable: {reason}");
        }
    }

    fn render<T: cpal::SizedSample + cpal::FromSample<f32>>(
        &self,
        out: &mut [T],
        channels: usize,
        bridge: &Mutex<Bridge>,
        track: bool,
        tap: impl FnOnce(&[T], u64),
    ) {
        out.fill(T::from_sample(0.));
        if self.admit_data() {
            self.render_admitted(out, channels, bridge, track, tap);
        }
    }

    fn render_admitted<T: cpal::SizedSample + cpal::FromSample<f32>>(
        &self,
        out: &mut [T],
        channels: usize,
        bridge: &Mutex<Bridge>,
        track: bool,
        tap: impl FnOnce(&[T], u64),
    ) {
        let frames = out.len() / channels;
        match bridge.try_lock() {
            Ok(mut b) => {
                if !self.admit_data() || !self.current(&b) {
                    return;
                }
                self.record(frames);
                self.seen.store(true, Ordering::Relaxed);
                b.callback_at = Instant::now();
                if b.status != "Ready" {
                    return;
                }
                let flags = render_ready(out, channels, &mut b, track);
                tap(out, flags);
            }
            Err(TryLockError::WouldBlock) => {
                let Ok(_miss) = self.miss_fence.try_lock() else {
                    // If retirement already published its state, count this
                    // invocation separately even while the fence is held.
                    self.admit_data();
                    return;
                };
                if !self.admit_data() {
                    return;
                }
                self.record(frames);
                if self.counters.is_some() {
                    CALLBACK_LOCK_MISSES.fetch_add(1, Ordering::Relaxed);
                }
                tap(out, 1);
            }
            Err(TryLockError::Poisoned(_)) => {}
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

trait NativeStop {
    fn pause(&self) -> Result<(), String>;
    fn dispose_stopped(&self) -> Result<(), String>;
}

impl NativeStop for cpal::Stream {
    fn pause(&self) -> Result<(), String> {
        StreamTrait::pause(self).map_err(|e| e.to_string())
    }

    fn dispose_stopped(&self) -> Result<(), String> {
        let cpal::platform::StreamInner::CoreAudio(stream) = self.as_inner();
        stream.dispose_stopped().map_err(|e| e.to_string())
    }
}

fn stop_native(
    stream: &impl NativeStop,
    paused: impl FnOnce(),
) -> Result<(), (&'static str, String)> {
    stream.pause().map_err(|e| ("pause", e))?;
    paused();
    stream.dispose_stopped().map_err(|e| ("dispose", e))
}

pub(crate) fn stop_and_release(stream: &cpal::Stream) -> Result<(), (&'static str, String)> {
    stop_native(stream, || {})
}

/// Retain the same owner on failure. No caller can install a replacement
/// until the native stop and disposal both return success.
struct NativeSlot<S>(Option<S>);

impl<S: NativeStop> NativeSlot<S> {
    fn open<E>(&mut self, build: impl FnOnce() -> Result<S, E>) -> Result<bool, E> {
        if self.0.is_some() {
            return Ok(false);
        }
        self.0 = Some(build()?);
        Ok(true)
    }

    fn start(
        &self,
        play: impl FnOnce(&S) -> Result<(), String>,
        commit: impl FnOnce() -> bool,
    ) -> Result<(), String> {
        play(self.0.as_ref().expect("start requires a native owner"))?;
        if !commit() {
            return Err("native error during start".into());
        }
        Ok(())
    }

    fn retire(&mut self, paused: impl FnOnce()) -> Result<(), (&'static str, String)> {
        if let Some(stream) = &self.0 {
            stop_native(stream, paused)?;
            self.0 = None;
        }
        Ok(())
    }

    fn retain_until_process_exit(&mut self) {
        if let Some(stream) = self.0.take() {
            // Native disposal is unconfirmed. Keep callback storage alive;
            // there is at most one such output owner and no future open.
            std::mem::forget(stream);
        }
    }
}

#[derive(PartialEq)]
struct Format {
    uid: String,
    object_id: u32,
    label: String,
    config: cpal::StreamConfig,
    sample: cpal::SampleFormat,
}

fn select_output() -> Result<(cpal::Device, Format), &'static str> {
    let endpoint = macos_audio::select(&cpal::default_host())?;
    let (config, sample) = output_config(&endpoint.device)?;
    Ok((
        endpoint.device,
        Format {
            uid: endpoint.identity.ok_or("endpoint_uid_missing")?,
            object_id: endpoint.object_id,
            label: endpoint.capture_label.ok_or("endpoint_label_missing")?,
            config,
            sample,
        },
    ))
}

struct Output {
    generation: Arc<Generation>,
    format: Format,
    opened: Instant,
}

impl Output {
    fn event(&self, reason: &str) -> Value {
        let g = &self.generation;
        json!({
            "generation": g.id, "reason": reason,
            "endpointUid": self.format.uid, "endpointName": self.format.label, "audioObjectId": self.format.object_id,
            "sampleRate": self.format.config.sample_rate.0,
            "channels": self.format.config.channels, "sampleFormat": format!("{:?}", self.format.sample),
            "selection": "explicitLoopback",
            "callbackBlocks": g.callbacks.load(Ordering::Relaxed),
            "callbackFrames": g.frames.load(Ordering::Relaxed),
            "lastCallbackBlockFrames": g.block_frames.load(Ordering::Relaxed),
            "retiredDataCallbacks": g.retired_data.load(Ordering::Relaxed),
            "retiredErrorCallbacks": g.retired_errors.load(Ordering::Relaxed),
        })
    }
}

fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    output: &Output,
    bridge: &Arc<Mutex<Bridge>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    f32: cpal::FromSample<T>,
{
    let bridge = bridge.clone();
    let pipeline = lock(&bridge).pipeline.clone();
    let generation = output.generation.clone();
    let error = generation.clone();
    let channels = usize::from(output.format.config.channels);
    device.build_output_stream(
        &output.format.config,
        move |out: &mut [T], _| {
            generation.render(
                out,
                channels,
                &bridge,
                pipeline.as_ref().is_some_and(|s| s.active()),
                |out, capture_flags| {
                    if let Some(s) = &pipeline {
                        s.rendered(out, capture_flags);
                    }
                },
            );
        },
        move |_| error.report_error(),
        None,
    )
}

fn activate(output: &Output, bridge: &mut Bridge) -> bool {
    let format = &output.format;
    if !output.generation.current(bridge)
        || output.generation.phase.load(Ordering::Acquire) != STARTING
    {
        return false;
    }
    if let Some(s) = &bridge.pipeline {
        s.output_generation(
            format.config.sample_rate.0,
            format.config.channels,
            format!("{:?}", format.sample),
            Some(format.uid.clone()),
            Some(format.label.clone()),
            Some(output.generation.id),
        );
    }
    // Publish Active only after the metadata and route are configured.
    // A real post-commit callback is still required before readiness.
    bridge.route_label = Some(format.label.clone());
    bridge.callback_at = Instant::now();
    output
        .generation
        .phase
        .compare_exchange(STARTING, ACTIVE, Ordering::Release, Ordering::Acquire)
        .is_ok()
}

fn stream_fault(output: &Output, bridge: &mut Bridge) -> Option<&'static str> {
    let g = &output.generation;
    if !g.current(bridge) {
        return Some("generation_lost");
    }
    if g.phase.load(Ordering::Acquire) & FAILED != 0 {
        return Some("output_failed");
    }
    if bridge.status == "Starting" && g.seen.load(Ordering::Relaxed) {
        bridge.status = "Ready".into();
    }
    match bridge.status.as_str() {
        "Ready" if bridge.callback_at.elapsed() > Duration::from_millis(500) => {
            Some("callback_stalled")
        }
        "Starting" if output.opened.elapsed() > Duration::from_secs(2) => Some("callback_stalled"),
        "Ready" | "Starting" => None,
        // The receiver can independently revoke the bridge after a panic.
        _ => Some("bridge_unavailable"),
    }
}

#[derive(Clone, Copy)]
struct Retirement {
    reason: &'static str,
    attempts: u8,
    next: Instant,
}

impl Retirement {
    fn new(reason: &'static str, now: Instant) -> Self {
        Self {
            reason,
            attempts: 0,
            next: now,
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.attempts < RETIRE_ATTEMPTS && now >= self.next
    }

    fn record_attempt(&mut self, now: Instant) {
        self.attempts += 1;
        self.next = now + RETIRE_INTERVAL;
    }
}

fn retire_slot(
    output: &Output,
    native: &mut NativeSlot<cpal::Stream>,
    retirement: &mut Retirement,
    bridge: &Mutex<Bridge>,
) -> bool {
    retirement.record_attempt(Instant::now());
    match native.retire(|| {
        output
            .generation
            .phase
            .fetch_or(NATIVE_PAUSED, Ordering::AcqRel);
    }) {
        Ok(()) => {
            if diagnostics::enabled() {
                let mut event = output.event(retirement.reason);
                event["stopResult"] = json!("paused_and_disposed");
                event["stopAttempt"] = json!(retirement.attempts);
                diagnostics::log("bridgeStreamStopped", event);
            }
            true
        }
        Err((operation, error)) => {
            lock(bridge).status = "Unavailable: native_retire_failed".into();
            eprintln!(
                "[esp32-audio] CoreAudio {operation} failed for generation {}: {error}",
                output.generation.id
            );
            if diagnostics::enabled() {
                let mut event = output.event(retirement.reason);
                event["stopResult"] = json!(operation);
                event["error"] = json!(error);
                event["stopAttempt"] = json!(retirement.attempts);
                diagnostics::log("bridgeStreamRetireFailed", event);
            }
            false
        }
    }
}

fn should_rebuild(
    current: &Format,
    selected: Result<&Format, &str>,
    healthy: bool,
    forced: bool,
) -> bool {
    forced || !healthy || selected != Ok(current)
}

fn open_output(
    bridge: &Arc<Mutex<Bridge>>,
    native: &mut NativeSlot<cpal::Stream>,
    counters: Option<Arc<StaleCounts>>,
    next_generation: &mut u64,
    reason: &'static str,
) -> Option<(Output, Option<&'static str>)> {
    let track = counters.is_some();
    let (device, format) = match select_output() {
        Ok(selected) => selected,
        Err(error) => {
            lock(bridge).status = format!("Unavailable: {error}");
            if track {
                diagnostics::log(
                    "bridgeStreamOpenFailed",
                    json!({"reason":reason,"error":error,"stage":"select"}),
                );
            }
            return None;
        }
    };
    *next_generation += 1;
    let candidate = Output {
        generation: Arc::new(Generation::new(*next_generation, counters)),
        format,
        opened: Instant::now(),
    };
    {
        let mut b = lock(bridge);
        b.close();
        b.status = "Starting".into();
        b.generation = Some(candidate.generation.clone());
    }
    if track {
        diagnostics::log("bridgeStreamOpenAttempt", candidate.event(reason));
    }
    let built = native.open(|| match candidate.format.sample {
        cpal::SampleFormat::F32 => build::<f32>(&device, &candidate, bridge),
        cpal::SampleFormat::I16 => build::<i16>(&device, &candidate, bridge),
        cpal::SampleFormat::U16 => build::<u16>(&device, &candidate, bridge),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    });
    match built {
        Err(err) => {
            candidate
                .generation
                .invalidate(&mut lock(bridge), "output_open_failed");
            if track {
                let mut event = candidate.event("output_open_failed");
                event["error"] = json!(err.to_string());
                diagnostics::log("bridgeStreamOpenFailed", event);
            }
            return None;
        }
        Ok(installed) => assert!(installed, "output owner exists before open"),
    }
    let started = native.start(
        |stream| stream.play().map_err(|error| error.to_string()),
        || activate(&candidate, &mut lock(bridge)),
    );
    let Err(error) = started else {
        return Some((candidate, None));
    };
    let failure = "output_start_failed";
    candidate.generation.invalidate(&mut lock(bridge), failure);
    if track {
        let mut event = candidate.event(failure);
        event["error"] = json!(error);
        diagnostics::log("bridgeStreamOpenFailed", event);
    }
    Some((candidate, Some(failure)))
}

pub(crate) fn start(bridge: Arc<Mutex<Bridge>>, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let pipeline = super::super::audio_pipeline::launch(stop.clone());
        lock(&bridge).pipeline = pipeline.clone();
        let track = diagnostics::enabled();
        let counters = track.then(|| Arc::new(StaleCounts::default()));
        let mut native = NativeSlot(None);
        let mut output: Option<Output> = None;
        let mut retiring: Option<Retirement> = None;
        let mut pending = Some("initial");
        let mut next_generation = 0;
        let mut opened_count = 0;
        let mut rechecks = 0;
        let mut last_check = Instant::now();
        let mut log = super::BridgeLog::new();
        let mut last_metrics = Instant::now();
        let mut last_stale = (0, 0, 0, 0);
        let mut recover_once = true;
        // Diagnostic exercise is opt-in, bounded, and needs no product UI.
        let mut exercises = if track {
            std::env::var("GPTW_AUDIO_DIAGNOSTIC_RECREATIONS")
                .ok()
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|n| *n <= 8)
                .unwrap_or(0)
        } else {
            0
        };
        let mut exercised_at = Instant::now();

        while !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            let (recheck, forced, healthy, fault) = {
                let mut b = lock(&bridge);
                let recheck = std::mem::take(&mut b.recheck);
                let forced = std::mem::take(&mut b.force_recheck);
                let fault = output
                    .as_ref()
                    .filter(|_| retiring.is_none())
                    .and_then(|o| stream_fault(o, &mut b));
                let healthy = b.ready();
                b.checking_recheck = recheck;
                (recheck, forced, healthy, fault)
            };
            if recheck {
                rechecks += 1;
                if forced {
                    recover_once = true;
                }
            }

            if let Some(retirement) = &mut retiring {
                if forced && retirement.attempts == RETIRE_ATTEMPTS {
                    *retirement = Retirement::new(retirement.reason, now);
                }
                if recheck {
                    pending = Some("recheck_recovery");
                    if track {
                        diagnostics::log(
                            "bridgeRecheck",
                            json!({"requestsServiced":rechecks,"reason":"waiting_for_retirement","forced":forced}),
                        );
                    }
                }
                if retirement.due(now)
                    && retire_slot(output.as_ref().unwrap(), &mut native, retirement, &bridge)
                {
                    retiring = None;
                    output = None;
                }
            } else if let Some(o) = &output {
                let inventory_due = now.duration_since(last_check) >= CHECK_INTERVAL;
                if inventory_due || recheck {
                    last_check = now;
                }
                let exercise = exercises > 0
                    && healthy
                    && now.duration_since(exercised_at) >= CHECK_INTERVAL
                    && {
                        let b = lock(&bridge);
                        !b.gate && b.token.is_empty()
                    };
                let reason = if let Some(fault) = fault {
                    if forced || std::mem::take(&mut recover_once) {
                        pending = Some(fault);
                    }
                    Some(fault)
                } else if exercise {
                    exercises -= 1;
                    exercised_at = now;
                    rechecks += 1;
                    Some("diagnostic_forced_recheck")
                } else if forced {
                    Some("manual_recheck")
                } else if recheck {
                    let selected = select_output().map(|(_, format)| format);
                    if should_rebuild(
                        &o.format,
                        selected.as_ref().map_err(|e| *e),
                        healthy || o.generation.active(),
                        false,
                    ) {
                        Some("endpoint_or_format_changed")
                    } else {
                        None
                    }
                } else if inventory_due
                    && !macos_audio::still_present(
                        &o.format.uid,
                        &o.format.label,
                        o.format.object_id,
                    )
                {
                    Some("endpoint_changed")
                } else {
                    None
                };
                if track && (recheck || exercise) {
                    diagnostics::log(
                        "bridgeRecheck",
                        json!({
                            "generation":o.generation.id, "requestsServiced":rechecks,
                            "forced":forced || exercise, "reason":reason.unwrap_or("same_endpoint_and_format"),
                        }),
                    );
                }
                if let Some(reason) = reason {
                    if fault.is_none() {
                        pending = Some(reason);
                    }
                    o.generation.invalidate(&mut lock(&bridge), reason);
                    retiring = Some(Retirement::new(reason, now));
                }
            } else if recheck {
                pending = Some("recheck_recovery");
                if track {
                    diagnostics::log(
                        "bridgeRecheck",
                        json!({"requestsServiced":rechecks,"reason":"no_current_stream","forced":forced}),
                    );
                }
            }

            if recheck {
                lock(&bridge).checking_recheck = false;
            }
            if output.is_none() && !stop.load(Ordering::Acquire) {
                if let Some(reason) = pending.take() {
                    if let Some((candidate, failure)) = open_output(
                        &bridge,
                        &mut native,
                        counters.clone(),
                        &mut next_generation,
                        reason,
                    ) {
                        if let Some(reason) = failure {
                            retiring = Some(Retirement::new(reason, Instant::now()));
                        } else {
                            opened_count += 1;
                            if track {
                                let mut event = candidate.event(reason);
                                event["openedCount"] = json!(opened_count);
                                diagnostics::log("bridgeStreamOpened", event);
                            }
                        }
                        output = Some(candidate);
                    }
                }
            }

            if let Some(c) = &counters {
                let stale = (
                    c.data.load(Ordering::Relaxed),
                    c.errors.load(Ordering::Relaxed),
                    c.post_stop_data.load(Ordering::Relaxed),
                    c.post_stop_errors.load(Ordering::Relaxed),
                );
                if (stale != last_stale && last_metrics.elapsed() >= CHECK_INTERVAL)
                    || last_metrics.elapsed() >= Duration::from_secs(10)
                {
                    last_metrics = Instant::now();
                    last_stale = stale;
                    diagnostics::log(
                        "bridgeStreamMetrics",
                        json!({
                            "current": output.as_ref().map(|o| o.event("snapshot")),
                            "activeGeneration": output.as_ref().filter(|o| o.generation.active()).map(|o| o.generation.id),
                            "openedCount":opened_count, "rechecksServiced":rechecks,
                            "staleDataCallbacks": stale.0, "staleErrorCallbacks": stale.1,
                            "postNativePauseDataCallbacks":stale.2, "postNativePauseErrorCallbacks":stale.3,
                        }),
                    );
                }
            }
            log.tick(
                &bridge,
                output
                    .as_ref()
                    .map(|o| o.opened.elapsed())
                    .unwrap_or_default(),
            );
            thread::sleep(Duration::from_millis(50));
        }

        if let Some(o) = &output {
            let reason = "workerStopped";
            o.generation.invalidate(&mut lock(&bridge), reason);
            let mut retirement = Retirement::new(reason, Instant::now());
            while !retire_slot(o, &mut native, &mut retirement, &bridge) {
                if retirement.attempts == RETIRE_ATTEMPTS {
                    native.retain_until_process_exit();
                    break;
                }
                thread::sleep(RETIRE_INTERVAL);
            }
        } else {
            let mut b = lock(&bridge);
            b.close();
            b.status = "Unavailable: stopped".into();
        }
        if let Some(pipeline) = pipeline {
            pipeline.join_worker();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        rc::Rc,
        sync::{mpsc, Barrier},
    };

    fn output(id: u64) -> Output {
        Output {
            generation: Arc::new(Generation::new(id, Some(Arc::default()))),
            format: Format {
                uid: "BlackHole2ch_UID".into(),
                object_id: 42,
                label: "BlackHole 2ch".into(),
                config: cpal::StreamConfig {
                    channels: 2,
                    sample_rate: cpal::SampleRate(48000),
                    buffer_size: cpal::BufferSize::Default,
                },
                sample: cpal::SampleFormat::F32,
            },
            opened: Instant::now(),
        }
    }

    fn register(bridge: &mut Bridge, output: &Output) {
        bridge.generation = Some(output.generation.clone());
        bridge.status = "Starting".into();
    }

    #[test]
    fn starting_is_silent_and_only_post_commit_data_makes_ready() {
        let bridge = Mutex::new(Bridge::default());
        let o = output(1);
        let g = &o.generation;
        register(&mut lock(&bridge), &o);
        let stamp = lock(&bridge).callback_at;
        let mut data = [1.; 4];
        g.render(&mut data, 2, &bridge, true, |_, _| panic!("starting B tap"));
        assert_eq!(data, [0.; 4]);
        assert_eq!(lock(&bridge).callback_at, stamp);
        assert!(activate(&o, &mut lock(&bridge)));
        assert_eq!(stream_fault(&o, &mut lock(&bridge)), None);
        assert!(!lock(&bridge).ready());
        g.render(&mut data, 2, &bridge, true, |_, _| {
            panic!("B tap before worker readiness")
        });
        assert_eq!(stream_fault(&o, &mut lock(&bridge)), None);
        assert!(lock(&bridge).ready());
        assert_eq!(g.frames.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn starting_error_prevents_commit_and_current_error_and_stall_request_retirement() {
        let mut bridge = Bridge::default();
        let starting = output(1);
        register(&mut bridge, &starting);
        starting.generation.report_error();
        assert!(!activate(&starting, &mut bridge));
        assert_eq!(stream_fault(&starting, &mut bridge), Some("output_failed"));
        starting
            .generation
            .invalidate(&mut bridge, "output_start_failed");

        let active = output(2);
        register(&mut bridge, &active);
        assert!(activate(&active, &mut bridge));
        bridge.status = "Ready".into();
        bridge.callback_at = Instant::now() - Duration::from_secs(1);
        assert_eq!(stream_fault(&active, &mut bridge), Some("callback_stalled"));
        bridge.callback_at = Instant::now();
        active.generation.report_error();
        assert!(!bridge.ready());
        assert_eq!(stream_fault(&active, &mut bridge), Some("output_failed"));
    }

    fn race_retirement(hold_bridge_during_callback: bool) {
        let bridge = Mutex::new(Bridge::default());
        let old = output(1);
        let new = output(2);
        let barrier = Barrier::new(2);
        let (go, resume) = mpsc::channel();
        {
            let mut b = lock(&bridge);
            register(&mut b, &old);
            assert!(activate(&old, &mut b));
        }
        thread::scope(|scope| {
            let generation = &old.generation;
            let bridge_ref = &bridge;
            let arrived = &barrier;
            let callback = scope.spawn(move || {
                assert!(generation.admit_data());
                arrived.wait();
                resume.recv().unwrap();
                generation.render_admitted(&mut [0.; 4], 2, bridge_ref, true, |_, _| {
                    panic!("retired B tap")
                });
            });
            barrier.wait();
            let mut b = lock(&bridge);
            generation.invalidate(&mut b, "manual_recheck");
            register(&mut b, &new);
            assert!(activate(&new, &mut b));
            let expected = b.callback_at;
            b.samples.push_back(0.25);
            b.gate = true;
            if hold_bridge_during_callback {
                go.send(()).unwrap();
                callback.join().unwrap();
                drop(b);
            } else {
                drop(b);
                go.send(()).unwrap();
                callback.join().unwrap();
            }
            old.generation.report_error();
            let mut b = lock(&bridge);
            assert!(b.gate);
            assert_eq!(b.callback_at, expected);
            assert_eq!(b.samples.front(), Some(&0.25));
            assert_eq!(b.rendered_frames, 0);
            assert_eq!(stream_fault(&new, &mut b), None);
            assert_eq!(b.status, "Starting");
            assert_eq!(old.generation.callbacks.load(Ordering::Relaxed), 0);
            assert_eq!(old.generation.retired_data.load(Ordering::Relaxed), 1);
            assert_eq!(old.generation.retired_errors.load(Ordering::Relaxed), 1);
        });
    }

    #[test]
    fn racing_retirement_fences_both_bridge_acquisition_and_lock_miss() {
        race_retirement(false);
        race_retirement(true);
    }

    #[test]
    fn stale_silence_formats_and_active_lock_miss() {
        let bridge = Mutex::new(Bridge::default());
        let active = output(1);
        let retired = output(2);
        let mut b = lock(&bridge);
        register(&mut b, &active);
        assert!(activate(&active, &mut b));
        retired.generation.invalidate(&mut b, "retire");
        retired
            .generation
            .phase
            .fetch_or(NATIVE_PAUSED, Ordering::AcqRel);
        let mut float = [1.; 4];
        let mut signed = [123i16; 4];
        let mut unsigned = [123u16; 4];
        retired
            .generation
            .render(&mut float, 2, &bridge, true, |_, _| panic!("stale B tap"));
        retired
            .generation
            .render(&mut signed, 2, &bridge, true, |_, _| panic!("stale B tap"));
        retired
            .generation
            .render(&mut unsigned, 2, &bridge, true, |_, _| {
                panic!("stale B tap")
            });
        assert_eq!(float, [0.; 4]);
        assert_eq!(signed, [0; 4]);
        assert_eq!(unsigned, [32768; 4]);
        assert_eq!(
            retired
                .generation
                .counters
                .as_ref()
                .unwrap()
                .post_stop_data
                .load(Ordering::Relaxed),
            3
        );
        let called = Cell::new(false);
        active
            .generation
            .render(&mut unsigned, 2, &bridge, true, |out, flags| {
                assert_eq!(out, [32768; 4]);
                assert_eq!(flags, 1);
                called.set(true);
            });
        assert!(called.get());
        assert_eq!(active.generation.callbacks.load(Ordering::Relaxed), 1);
        assert_eq!(retired.generation.callbacks.load(Ordering::Relaxed), 0);
    }

    struct FakeStream {
        pause_fails: Cell<bool>,
        dispose_fails: Cell<bool>,
        events: Rc<std::cell::RefCell<Vec<&'static str>>>,
        bridge: Arc<Mutex<Bridge>>,
    }

    impl NativeStop for FakeStream {
        fn pause(&self) -> Result<(), String> {
            assert!(
                !self.bridge.try_lock().unwrap().gate,
                "gate open during native stop"
            );
            self.events.borrow_mut().push("pause");
            if self.pause_fails.get() {
                Err("pause OSStatus".into())
            } else {
                Ok(())
            }
        }

        fn dispose_stopped(&self) -> Result<(), String> {
            assert!(
                self.bridge.try_lock().is_ok(),
                "Bridge held during disposal"
            );
            self.events.borrow_mut().push("dispose");
            if self.dispose_fails.get() {
                Err("dispose OSStatus".into())
            } else {
                Ok(())
            }
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.events.borrow_mut().push("drop");
        }
    }

    #[test]
    fn all_retirement_reasons_stop_and_dispose_before_replacement() {
        for reason in [
            "manual_recheck",
            "diagnostic_forced_recheck",
            "endpoint_changed",
            "endpoint_or_format_changed",
            "callback_stalled",
            "output_failed",
            "workerStopped",
            "output_start_failed",
            "bridge_unavailable",
        ] {
            let bridge = Arc::new(Mutex::new(Bridge::default()));
            let o = output(1);
            let events = Rc::new(std::cell::RefCell::new(Vec::new()));
            let make = || -> Result<FakeStream, ()> {
                events.borrow_mut().push("build");
                Ok(FakeStream {
                    pause_fails: Cell::new(false),
                    dispose_fails: Cell::new(false),
                    bridge: bridge.clone(),
                    events: events.clone(),
                })
            };
            let mut slot = NativeSlot(None);
            assert_eq!(slot.open(make), Ok(true));
            {
                let mut b = lock(&bridge);
                register(&mut b, &o);
                b.gate = reason != "output_start_failed";
                o.generation.invalidate(&mut b, reason);
                assert!(!b.gate && !b.ready() && b.route_label.is_none());
            }
            assert_eq!(slot.open(make), Ok(false));
            slot.retire(|| events.borrow_mut().push("pause_confirmed"))
                .unwrap();
            if reason != "workerStopped" {
                assert_eq!(slot.open(make), Ok(true));
            }
            let mut expected = vec!["build", "pause", "pause_confirmed", "dispose", "drop"];
            if reason != "workerStopped" {
                expected.push("build");
            }
            assert_eq!(*events.borrow(), expected, "{reason}");
        }
    }

    #[test]
    fn play_failure_keeps_the_native_owner_for_retirement() {
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut slot = NativeSlot(Some(FakeStream {
            pause_fails: Cell::new(false),
            dispose_fails: Cell::new(false),
            events: events.clone(),
            bridge: Arc::new(Mutex::new(Bridge::default())),
        }));
        let start = slot.start(
            |_| {
                events.borrow_mut().push("play");
                Err("partial native start".into())
            },
            || panic!("failed play committed"),
        );
        assert_eq!(start, Err("partial native start".into()));
        assert_eq!(
            slot.open(|| -> Result<FakeStream, ()> { panic!("opened over failed start") }),
            Ok(false)
        );
        slot.retire(|| {}).unwrap();
        assert_eq!(*events.borrow(), ["play", "pause", "dispose", "drop"]);
    }

    #[test]
    fn failed_pause_or_dispose_keeps_owner_and_retry_budget_is_bounded() {
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut slot = NativeSlot(Some(FakeStream {
            pause_fails: Cell::new(true),
            dispose_fails: Cell::new(true),
            events: events.clone(),
            bridge: Arc::new(Mutex::new(Bridge::default())),
        }));
        let now = Instant::now();
        let mut retry = Retirement::new("output_failed", now);
        for attempt in 0..RETIRE_ATTEMPTS {
            let tick = now + RETIRE_INTERVAL * u32::from(attempt);
            assert!(retry.due(tick));
            retry.record_attempt(tick);
            assert!(!retry.due(tick));
            assert_eq!(
                slot.retire(|| panic!("failed pause")).unwrap_err().0,
                "pause"
            );
            assert_eq!(
                slot.open(|| -> Result<FakeStream, ()> { panic!("opened over live unit") }),
                Ok(false)
            );
        }
        assert!(!retry.due(now + Duration::from_secs(10)));
        assert_eq!(*events.borrow(), ["pause", "pause", "pause"]);
        slot.0.as_ref().unwrap().pause_fails.set(false);
        assert_eq!(slot.retire(|| {}).unwrap_err().0, "dispose");
        assert!(slot.0.is_some());
        slot.0.as_ref().unwrap().dispose_fails.set(false);
        slot.retire(|| {}).unwrap();
        assert!(slot.0.is_none());
        assert_eq!(
            *events.borrow(),
            ["pause", "pause", "pause", "pause", "dispose", "pause", "dispose", "drop"]
        );
    }

    #[test]
    fn build_failure_leaves_no_native_owner_and_recheck_coalesces_without_forcing() {
        let mut slot: NativeSlot<FakeStream> = NativeSlot(None);
        assert_eq!(
            slot.open(|| Err("partial native build")),
            Err("partial native build")
        );
        assert!(slot.0.is_none());
        let mut b = Bridge::default();
        b.request_recheck(true);
        b.request_recheck(true);
        assert!(std::mem::take(&mut b.recheck));
        assert!(!b.recheck);
        assert!(!b.force_recheck);
        b.request_recheck(false);
        b.request_recheck(true);
        assert!(b.recheck && b.force_recheck);
        let current = output(1).format;
        assert!(!should_rebuild(&current, Ok(&current), true, false));
        assert!(should_rebuild(&current, Ok(&current), true, true));
        assert!(should_rebuild(&current, Ok(&current), false, false));
        assert!(should_rebuild(
            &current,
            Err("device disappeared"),
            true,
            false
        ));
        let mut changed = output(2).format;
        changed.config.channels = 4;
        assert!(should_rebuild(&current, Ok(&changed), true, false));
    }

    #[test]
    #[ignore = "Opt-in native silence probe; requires idle explicit BlackHole output"]
    fn native_blackhole_silent_lifecycle_probe() {
        let (device, format) = select_output().expect("explicit BlackHole endpoint");
        assert_eq!(
            std::env::var("GPTW_AUDIO_LIFECYCLE_PROBE_UID").as_deref(),
            Ok(format.uid.as_str()),
            "explicit UID must match selected virtual loopback"
        );
        let status = std::process::Command::new("pgrep")
            .args(["-x", "gpt-wrapper"])
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(1),
            "quit all GPT Wrapper instances first"
        );
        use cpal::traits::HostTrait;
        if let Some(default) = cpal::default_host().default_output_device() {
            assert_ne!(
                macos_audio::object_id(&default),
                format.object_id,
                "probe requires a non-default BlackHole output"
            );
        }
        assert_eq!(
            format.sample,
            cpal::SampleFormat::F32,
            "probe expects the observed F32 BlackHole format"
        );

        for generation in 1..=6 {
            let callbacks = Arc::new(AtomicU64::new(0));
            let c = callbacks.clone();
            let errors = Arc::new(AtomicU64::new(0));
            let e = errors.clone();
            let callback_owner = Arc::downgrade(&c);
            let stream = device
                .build_output_stream(
                    &format.config,
                    move |buffer: &mut [f32], _| {
                        buffer.fill(0.);
                        c.fetch_add(1, Ordering::Relaxed);
                    },
                    move |_| {
                        e.fetch_add(1, Ordering::Relaxed);
                    },
                    None,
                )
                .unwrap();
            assert_eq!(callbacks.load(Ordering::Relaxed), 0);
            stream.play().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while callbacks.load(Ordering::Relaxed) < 5 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            StreamTrait::pause(&stream).expect("native AudioOutputUnitStop");
            assert_eq!(errors.load(Ordering::Relaxed), 0);
            let stopped = callbacks.load(Ordering::Relaxed);
            assert!(stopped >= 5, "expected live callbacks before stop");
            thread::sleep(Duration::from_millis(100));
            assert_eq!(
                callbacks.load(Ordering::Relaxed),
                stopped,
                "callback after successful pause"
            );
            NativeStop::dispose_stopped(&stream).expect("native AudioComponentInstanceDispose");
            drop(stream);
            assert_eq!(
                callback_owner.strong_count(),
                1,
                "only the test's counter owner remains"
            );
            eprintln!("probe generation={generation} uid={} callbacks={stopped} pause=ok dispose=ok postStop=0", format.uid);
        }
    }
}
