//! Push-to-talk and tap-to-speak microphone capture.
//!
//! The default input device is opened only when a recording starts and its stream is dropped the
//! moment the recording stops, is cancelled, ends at an endpoint, or the recorder is dropped, so
//! the operating system's microphone indicator is on only while Lines is listening.
//!
//! The real-time audio callback downmixes whatever the device delivers (`f32`, `i16`, `u16`, any
//! channel count) to mono `f32` and pushes it into an `rtrb` ring buffer: no heap allocation and no
//! lock. A dedicated `lines-ptt` drain thread resamples to 16 kHz and appends 16-bit little-endian
//! PCM to one buffer allocated up front ([`MAX_PTT_PCM_BYTES`], 60 s), which is a
//! [`Zeroizing`] vector: audio never touches disk and is wiped when dropped.
//!
//! The drain thread also reports a level every [`LEVEL_INTERVAL`], answers snapshot requests for
//! live previews, and in tap-to-speak mode runs a [`SpeechEndpointer`] over 20 ms frames, ending
//! the recording by itself when the speaker stops (or never starts). Every recording has an id and
//! every cancel bumps a cancel generation, so a late cancel never stops a newer recording and audio
//! from a cancelled take is never transcribed.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{
    SampleFormat, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, RingBuffer};
use zeroize::Zeroizing;

use crate::{
    SAMPLE_RATE_HZ, VoiceError, VoiceResult,
    endpoint::{EndpointReason, EndpointState, EndpointerConfig, FRAME_SAMPLES, SpeechEndpointer},
};

/// Longest recording: 60 s.
pub const MAX_PTT_DURATION_SECS: usize = 60;
/// Largest number of 16 kHz mono samples kept (`960_000`).
pub const MAX_PTT_SAMPLES: usize = SAMPLE_RATE_HZ as usize * MAX_PTT_DURATION_SECS;
/// Largest PCM16 buffer (`1_920_000` bytes).
pub const MAX_PTT_PCM_BYTES: usize = MAX_PTT_SAMPLES * 2;
/// How often a level is reported while recording.
pub const LEVEL_INTERVAL: Duration = Duration::from_millis(50);
/// Shortest recording worth a live preview: 1.5 s of 16 kHz PCM16.
pub const MIN_PREVIEW_PCM_BYTES: usize = SAMPLE_RATE_HZ as usize * 2 * 3 / 2;
/// Relative heights of the five level bars, centre tallest.
pub const BAR_WEIGHTS: [f32; 5] = [0.55, 0.8, 1.0, 0.75, 0.5];
/// How long a snapshot request waits for the drain thread.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(500);
/// Longest wait for the microphone to open. A device that hangs longer is abandoned.
const MIC_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause between drains of the ring buffer.
const DRAIN_PERIOD: Duration = Duration::from_millis(8);
/// Bytes of one 20 ms endpointer frame.
const FRAME_BYTES: usize = FRAME_SAMPLES * 2;

/// One level report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioLevel {
    /// RMS loudness, `-60..=0 dBFS` mapped onto `0.0..=1.0`.
    pub level: f32,
    /// Absolute peak sample, clamped to `0.0..=1.0`.
    pub peak: f32,
}

/// The five bar heights (`0.0..=1.0`) for `level`, shaped by [`BAR_WEIGHTS`].
#[must_use]
pub fn bar_heights(level: AudioLevel) -> [f32; 5] {
    let l = if level.level.is_finite() {
        level.level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    BAR_WEIGHTS.map(|w| (l * w).clamp(0.0, 1.0))
}

/// Receives levels on the drain thread. Must return quickly.
pub type LevelCallback = Box<dyn FnMut(AudioLevel) + Send + 'static>;
/// Called once, on the drain thread, when a tap-to-speak recording ends by itself.
pub type EndpointCallback = Box<dyn FnOnce(EndpointEvent) + Send + 'static>;

/// A tap-to-speak recording ended by itself. Call [`PttRecorder::stop`] to collect its audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointEvent {
    /// The recording that ended.
    pub id: u64,
    /// `Endpointed { .. }` or `NoSpeechTimeout`.
    pub state: EndpointState,
}

/// Tap-to-speak: run an endpointer over the recording and end it when the speaker stops.
pub struct TapToSpeak {
    pub config: EndpointerConfig,
    pub on_endpoint: EndpointCallback,
}

impl TapToSpeak {
    /// Tap-to-speak that reports its endpoint on a channel.
    #[must_use]
    pub fn channel(config: EndpointerConfig) -> (Self, mpsc::Receiver<EndpointEvent>) {
        let (tx, rx) = mpsc::sync_channel(1);
        let on_endpoint: EndpointCallback = Box::new(move |event| {
            let _ = tx.try_send(event);
        });
        (
            Self {
                config,
                on_endpoint,
            },
            rx,
        )
    }
}

/// What a recording reports while it runs.
#[derive(Default)]
pub struct CaptureOptions {
    /// Level reports every [`LEVEL_INTERVAL`].
    pub levels: Option<LevelCallback>,
    /// Tap-to-speak mode; `None` is push-to-talk (the caller stops the recording). A push-to-talk
    /// take that ends by itself (60 s buffer full, microphone failure) sends no event: its levels
    /// stop and [`PttRecorder::is_recording`] turns false.
    ///
    /// The endpoint callback runs on the drain thread: hand the event to another thread (as
    /// [`TapToSpeak::channel`] does) rather than calling the recorder from inside it.
    pub tap_to_speak: Option<TapToSpeak>,
}

/// Maps an RMS amplitude onto `0.0..=1.0` over `-60..=0 dBFS`. Non-finite input is 0.
#[must_use]
pub fn normalize_rms(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0.0;
    }
    ((20.0 * rms.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// RMS and peak over the samples drained since the last report.
#[derive(Debug, Clone)]
pub struct LevelMeter {
    sum_sq: f64,
    peak: f32,
    count: usize,
    last: Instant,
    interval: Duration,
}

impl LevelMeter {
    #[must_use]
    pub fn new(interval: Duration, now: Instant) -> Self {
        Self {
            sum_sq: 0.0,
            peak: 0.0,
            count: 0,
            last: now,
            interval,
        }
    }

    /// Adds samples. Non-finite samples count as silence.
    pub fn feed(&mut self, samples: &[f32]) {
        for &sample in samples {
            let s = if sample.is_finite() { sample } else { 0.0 };
            self.sum_sq += f64::from(s) * f64::from(s);
            self.peak = self.peak.max(s.abs());
        }
        self.count += samples.len();
    }

    /// A level once `interval` has passed since the last one; starts a new window.
    pub fn take_if_due(&mut self, now: Instant) -> Option<AudioLevel> {
        if now.duration_since(self.last) < self.interval {
            return None;
        }
        let rms = if self.count == 0 {
            0.0
        } else {
            (self.sum_sq / self.count as f64).sqrt() as f32
        };
        let level = AudioLevel {
            level: normalize_rms(rms),
            peak: self.peak.clamp(0.0, 1.0),
        };
        self.sum_sq = 0.0;
        self.peak = 0.0;
        self.count = 0;
        self.last = now;
        Some(level)
    }
}

/// Streaming linear resampler from any rate to 16 kHz PCM16 LE.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    source_rate_hz: u32,
    target_rate_hz: u32,
    step: f64,
    phase: f64,
    prev: Option<f32>,
}

impl LinearResampler {
    #[must_use]
    pub fn new(source_rate_hz: u32, target_rate_hz: u32) -> Self {
        let src = source_rate_hz.max(1);
        let dst = target_rate_hz.max(1);
        Self {
            source_rate_hz: src,
            target_rate_hz: dst,
            step: f64::from(src) / f64::from(dst),
            phase: 0.0,
            prev: None,
        }
    }

    /// Resamples `input` onto the end of `out` as PCM16 LE, never past `max_bytes` (so `out`, if
    /// allocated with that capacity, never reallocates). Returns `true` once `max_bytes` is
    /// reached.
    pub fn push_chunk(&mut self, input: &[f32], out: &mut Vec<u8>, max_bytes: usize) -> bool {
        if out.len() + 2 > max_bytes {
            return true;
        }
        if input.is_empty() {
            return false;
        }
        if self.source_rate_hz == self.target_rate_hz {
            for &sample in input {
                if out.len() + 2 > max_bytes {
                    return true;
                }
                push_pcm16_le(sample, out);
            }
            return out.len() + 2 > max_bytes;
        }
        // One sample of look-behind across chunks keeps the interpolation continuous.
        let mut rest = input;
        let mut prev = match self.prev {
            Some(prev) => prev,
            None => {
                rest = &input[1..];
                input[0]
            }
        };
        for &curr in rest {
            while self.phase < 1.0 {
                if out.len() + 2 > max_bytes {
                    self.prev = Some(prev);
                    return true;
                }
                push_pcm16_le(prev + (curr - prev) * self.phase as f32, out);
                self.phase += self.step;
            }
            self.phase -= 1.0;
            prev = curr;
        }
        self.prev = Some(prev);
        out.len() + 2 > max_bytes
    }
}

#[inline]
fn push_pcm16_le(sample: f32, out: &mut Vec<u8>) {
    let clamped = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let scaled = (clamped * f32::from(i16::MAX)).round() as i16;
    out.extend_from_slice(&scaled.to_le_bytes());
}

/// Downmixes interleaved frames to mono into the ring buffer. Runs on the real-time audio thread:
/// no allocation, no lock; drops samples rather than block if the drain thread falls behind.
pub fn downmix_to_mono_f32<T: Copy>(
    interleaved: &[T],
    channels: usize,
    to_f32: impl Fn(T) -> f32,
    producer: &mut Producer<f32>,
) {
    // A driver can hand over NaN or infinities: each becomes silence before it is summed, so one
    // bad channel never poisons the frame.
    let finite = |s: T| {
        let v = to_f32(s);
        if v.is_finite() { v } else { 0.0 }
    };
    let ch = channels.max(1);
    if ch == 1 {
        for &sample in interleaved {
            let _ = producer.push(finite(sample));
        }
        return;
    }
    let inv = 1.0 / ch as f32;
    for frame in interleaved.chunks_exact(ch) {
        let sum: f32 = frame.iter().map(|&s| finite(s)).sum();
        let _ = producer.push(sum * inv);
    }
}

/// Ring buffer slots for a device rate: two seconds of headroom for the drain thread, kept
/// between 16 384 slots and two seconds at 768 kHz whatever rate a driver reports.
#[must_use]
pub fn ring_capacity(source_rate: u32) -> usize {
    (source_rate as usize)
        .saturating_mul(2)
        .clamp(16_384, 1_536_000)
}

/// Peak normalization target: about -6 dBFS.
const NORMALIZE_TARGET_PEAK: f32 = 16_384.0;
/// Below this peak (about -54 dBFS) a take is room silence and left alone.
const NORMALIZE_MIN_PEAK: u16 = 65;
/// Largest gain applied: +24 dB.
const NORMALIZE_MAX_GAIN: f32 = 16.0;

/// Bounded peak normalization of PCM16 LE in place. Raw OS microphone streams have no automatic
/// gain control, so ordinary speech can sit near -38 dBFS; it is raised towards -6 dBFS by at most
/// +24 dB. Silence (below -54 dBFS) and takes already at -6 dBFS or louder are untouched.
pub fn normalize_pcm16_le_in_place(pcm: &mut [u8]) {
    let peak = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b).unsigned_abs())
        .max()
        .unwrap_or(0);
    if peak < NORMALIZE_MIN_PEAK || f32::from(peak) >= NORMALIZE_TARGET_PEAK {
        return;
    }
    let gain = (NORMALIZE_TARGET_PEAK / f32::from(peak)).min(NORMALIZE_MAX_GAIN);
    for chunk in pcm.as_chunks_mut::<2>().0 {
        let scaled = (f32::from(i16::from_le_bytes(*chunk)) * gain)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        *chunk = scaled.to_le_bytes();
    }
}

/// PCM16 LE to `f32` in `[-1, 1)`, in a buffer wiped when dropped.
#[must_use]
pub fn pcm16_le_to_f32(pcm: &[u8]) -> Zeroizing<Vec<f32>> {
    let mut out = Zeroizing::new(Vec::with_capacity(pcm.len() / 2));
    out.extend(
        pcm.as_chunks::<2>()
            .0
            .iter()
            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0),
    );
    out
}

/// Drains everything in `consumer` through `resampler` into `out`, feeding `meter` if given.
/// Returns `true` once `max_bytes` is reached.
pub fn drain_consumer(
    consumer: &mut Consumer<f32>,
    resampler: &mut LinearResampler,
    out: &mut Vec<u8>,
    max_bytes: usize,
    meter: Option<&mut LevelMeter>,
) -> bool {
    let available = consumer.slots();
    if available == 0 {
        return out.len() + 2 > max_bytes;
    }
    let Ok(chunk) = consumer.read_chunk(available) else {
        return out.len() + 2 > max_bytes;
    };
    let (first, second) = chunk.as_slices();
    if let Some(meter) = meter {
        meter.feed(first);
        meter.feed(second);
    }
    let full =
        resampler.push_chunk(first, out, max_bytes) || resampler.push_chunk(second, out, max_bytes);
    chunk.commit_all();
    full
}

/// Feeds new PCM16 from the recording buffer to an endpointer, 20 ms at a time, with no
/// allocation.
#[derive(Debug, Clone)]
pub struct EndpointFeeder {
    endpointer: SpeechEndpointer,
    fed: usize,
}

impl EndpointFeeder {
    #[must_use]
    pub fn new(endpointer: SpeechEndpointer) -> Self {
        Self { endpointer, fed: 0 }
    }

    /// Feeds every whole frame of `pcm` past what was already fed. Returns the state once it is
    /// terminal.
    pub fn feed(&mut self, pcm: &[u8]) -> Option<EndpointState> {
        let mut frame = [0_i16; FRAME_SAMPLES];
        while !self.endpointer.state().is_terminal() && pcm.len() >= self.fed + FRAME_BYTES {
            let bytes = &pcm[self.fed..self.fed + FRAME_BYTES];
            for (sample, b) in frame.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *sample = i16::from_le_bytes(*b);
            }
            self.endpointer.push_i16(&frame);
            self.fed += FRAME_BYTES;
        }
        let state = self.endpointer.state();
        state.is_terminal().then_some(state)
    }

    #[must_use]
    pub fn endpointer(&self) -> &SpeechEndpointer {
        &self.endpointer
    }
}

/// A request for a copy of the audio so far.
type SnapshotRequest = mpsc::SyncSender<Zeroizing<Vec<u8>>>;

/// What a capture thread gets.
pub struct CaptureCtx {
    /// The recording's id.
    pub id: u64,
    /// Set when the recording should end.
    pub stop: Arc<AtomicBool>,
    /// Set by the capture thread once the take has ended by itself, before its endpoint event.
    pub ended: Arc<AtomicBool>,
    /// Answer once: `Ok` when the microphone is open, `Err` otherwise.
    pub init: mpsc::SyncSender<Result<(), String>>,
    /// Snapshot requests, answered with a copy of the audio so far.
    pub snapshots: mpsc::Receiver<SnapshotRequest>,
    /// Level reports and tap-to-speak.
    pub options: CaptureOptions,
}

impl CaptureCtx {
    /// Answers every pending snapshot request with a normalized copy of `pcm`.
    pub fn serve_snapshots(&self, pcm: &[u8]) {
        while let Ok(reply) = self.snapshots.try_recv() {
            let mut copy = Zeroizing::new(Vec::with_capacity(pcm.len()));
            copy.extend_from_slice(pcm);
            normalize_pcm16_le_in_place(&mut copy);
            let _ = reply.try_send(copy);
        }
    }
}

/// The body of a capture thread: the real microphone, or a fake in tests.
type CaptureBody = Box<dyn FnOnce(CaptureCtx) -> Result<Zeroizing<Vec<u8>>, String> + Send>;

impl ActiveCapture {
    /// Whether the take is over (its thread returned, or it is about to after ending itself).
    fn is_done(&self) -> bool {
        self.ended.load(Ordering::Acquire) || self.join.is_finished()
    }
}

struct ActiveCapture {
    id: u64,
    /// The cancel generation when the recording started: any cancel since makes its audio stale.
    cancel_generation: u64,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    snapshots: mpsc::Sender<SnapshotRequest>,
    join: JoinHandle<Result<Zeroizing<Vec<u8>>, String>>,
}

/// A finished recording: 16 kHz mono PCM16 LE, normalized, wiped when dropped.
pub struct StoppedCapture {
    pub pcm: Zeroizing<Vec<u8>>,
    pub id: u64,
    pub cancel_generation: u64,
}

/// A normalized copy of a recording still in progress.
pub struct CaptureSnapshot {
    pub pcm: Zeroizing<Vec<u8>>,
    pub id: u64,
    pub cancel_generation: u64,
}

/// Thread-safe controller for open-on-press, drop-on-release capture.
#[derive(Default)]
pub struct PttRecorder {
    active: Mutex<Option<ActiveCapture>>,
    /// Id of the newest recording started; ids start at 1.
    started: AtomicU64,
    /// Bumped by every cancel request, at the moment it is made.
    cancels: AtomicU64,
    /// Tests only: runs inside `request_cancel`, between its two atomic steps.
    #[cfg(test)]
    cancel_race_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl PttRecorder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the default input device and starts recording into RAM. Returns the recording id.
    pub fn start(&self, options: CaptureOptions) -> VoiceResult<u64> {
        self.start_with(options, Box::new(run_capture_thread))
    }

    /// Starts a recording whose capture thread runs `body` (the microphone, or a test fake).
    ///
    /// Holds the recorder's state lock while the microphone opens, for at most
    /// [`MIC_OPEN_TIMEOUT`]; call it off the UI thread.
    pub fn start_with(&self, options: CaptureOptions, body: CaptureBody) -> VoiceResult<u64> {
        if let Some(tap) = &options.tap_to_speak {
            tap.config.validate()?;
        }
        let mut guard = self.lock()?;
        if let Some(existing) = guard.as_ref() {
            if !existing.is_done() {
                return Err(VoiceError::Microphone("already recording".to_owned()));
            }
            // A tap-to-speak take that ended by itself and was never collected.
            if let Some(finished) = guard.take() {
                let _ = finished.join.join();
            }
        }
        // A cancel requested while the microphone is still opening must win. Sequentially
        // consistent with `request_cancel`: either that cancel's id read sees this start (and
        // `cancel_through` stops it), or this start's later `cancelled_since` sees the cancel.
        let cancel_generation = self.cancels.load(Ordering::SeqCst);
        let id = self.started.fetch_add(1, Ordering::SeqCst) + 1;
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = mpsc::sync_channel(1);
        let (snap_tx, snap_rx) = mpsc::channel();
        let ctx = CaptureCtx {
            id,
            stop: Arc::clone(&stop),
            ended: Arc::clone(&ended),
            init: init_tx,
            snapshots: snap_rx,
            options,
        };
        let join = thread::Builder::new()
            .name("lines-ptt".to_owned())
            .spawn(move || body(ctx))
            .map_err(|err| {
                VoiceError::Microphone(format!("cannot start the capture thread: {err}"))
            })?;
        match init_rx.recv_timeout(MIC_OPEN_TIMEOUT) {
            Ok(Ok(())) if self.cancelled_since(cancel_generation) => {
                stop.store(true, Ordering::Release);
                let _ = join.join();
                Err(VoiceError::Cancelled)
            }
            Ok(Ok(())) => {
                *guard = Some(ActiveCapture {
                    id,
                    cancel_generation,
                    stop,
                    ended,
                    snapshots: snap_tx,
                    join,
                });
                Ok(id)
            }
            Ok(Err(message)) => {
                let _ = join.join();
                Err(VoiceError::Microphone(message))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The device hangs: leave the thread to close it whenever it returns.
                stop.store(true, Ordering::Release);
                drop(join);
                Err(VoiceError::Microphone(
                    "the microphone did not open in time".to_owned(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = join.join();
                Err(VoiceError::Microphone(
                    "the capture thread exited before the microphone opened".to_owned(),
                ))
            }
        }
    }

    fn lock(&self) -> VoiceResult<std::sync::MutexGuard<'_, Option<ActiveCapture>>> {
        self.active
            .lock()
            .map_err(|_| VoiceError::Microphone("capture state lock poisoned".to_owned()))
    }

    /// Stops the recording (closing the microphone at once) and returns its audio with the cancel
    /// generation it was taken under, or `None` if nothing is recording.
    pub fn stop(&self) -> VoiceResult<Option<StoppedCapture>> {
        let capture = self.lock()?.take();
        let Some(capture) = capture else {
            return Ok(None);
        };
        capture.stop.store(true, Ordering::Release);
        let pcm = capture
            .join
            .join()
            .map_err(|_| VoiceError::Microphone("the capture thread panicked".to_owned()))?
            .map_err(VoiceError::Microphone)?;
        Ok(Some(StoppedCapture {
            pcm,
            id: capture.id,
            cancel_generation: capture.cancel_generation,
        }))
    }

    /// Records a cancel at once and returns the newest recording id it covers. Pass it to
    /// [`Self::cancel_through`], which may run later: a recording started after this call is
    /// never cancelled by it.
    pub fn request_cancel(&self) -> u64 {
        // Generation first, then the id, both sequentially consistent with `start_with` (which
        // reads the generation, then takes its id, then checks the generation again once the
        // microphone is open). A racing start either sees the bumped generation after opening and
        // is refused, or took its id before this read and is covered by `through`: a stale
        // recording can never be left with the microphone open.
        self.cancels.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        if let Some(hook) = self.cancel_race_hook.lock().ok().and_then(|mut h| h.take()) {
            hook();
        }
        self.started.load(Ordering::SeqCst)
    }

    /// Cancels the recording if its id is at most `through`, closing the microphone and wiping
    /// its audio.
    pub fn cancel_through(&self, through: u64) {
        let capture = self.active.lock().ok().and_then(|mut guard| {
            guard
                .as_ref()
                .is_some_and(|active| active.id <= through)
                .then(|| guard.take())
                .flatten()
        });
        if let Some(capture) = capture {
            capture.stop.store(true, Ordering::Release);
            // The audio is dropped here, and wiped.
            let _ = capture.join.join();
        }
    }

    /// Cancels any recording now.
    pub fn cancel(&self) {
        let through = self.request_cancel();
        self.cancel_through(through);
    }

    /// The current cancel generation.
    #[must_use]
    pub fn cancel_generation(&self) -> u64 {
        self.cancels.load(Ordering::SeqCst)
    }

    /// Whether a cancel happened after `cancel_generation` was read: audio taken under it must be
    /// dropped, never transcribed.
    #[must_use]
    pub fn cancelled_since(&self, cancel_generation: u64) -> bool {
        self.cancels.load(Ordering::SeqCst) != cancel_generation
    }

    /// Whether recording `id` is still in progress and nothing was cancelled since.
    #[must_use]
    pub fn is_current(&self, id: u64, cancel_generation: u64) -> bool {
        !self.cancelled_since(cancel_generation)
            && self.active.lock().ok().is_some_and(|guard| {
                guard
                    .as_ref()
                    .is_some_and(|active| active.id == id && !active.is_done())
            })
    }

    /// Whether a recording is in progress.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.active
            .lock()
            .ok()
            .is_some_and(|guard| guard.as_ref().is_some_and(|active| !active.is_done()))
    }

    /// A normalized copy of the audio so far, if a recording is in progress and has at least
    /// `min_bytes` ([`MIN_PREVIEW_PCM_BYTES`] for a live preview). Waits at most half a second.
    pub fn snapshot(&self, min_bytes: usize) -> Option<CaptureSnapshot> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let (id, cancel_generation) = {
            let guard = self.active.lock().ok()?;
            let active = guard.as_ref()?;
            if active.is_done() {
                return None;
            }
            active.snapshots.send(reply_tx).ok()?;
            (active.id, active.cancel_generation)
        };
        let pcm = reply_rx.recv_timeout(SNAPSHOT_TIMEOUT).ok()?;
        (pcm.len() >= min_bytes).then_some(CaptureSnapshot {
            pcm,
            id,
            cancel_generation,
        })
    }
}

impl Drop for PttRecorder {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn fail(
    init: &mpsc::SyncSender<Result<(), String>>,
    message: String,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let _ = init.send(Err(message.clone()));
    Err(message)
}

fn run_capture_thread(mut ctx: CaptureCtx) -> Result<Zeroizing<Vec<u8>>, String> {
    let tap = match ctx.options.tap_to_speak.take() {
        Some(tap) => match SpeechEndpointer::new(tap.config) {
            Ok(endpointer) => Some((EndpointFeeder::new(endpointer), tap.on_endpoint)),
            Err(err) => return fail(&ctx.init, err.to_string()),
        },
        None => None,
    };
    let host = cpal::default_host();
    let Some(device) = host.default_input_device() else {
        return fail(&ctx.init, "no default microphone was found".to_owned());
    };
    let supported = match device.default_input_config() {
        Ok(config) => config,
        Err(err) => {
            return fail(
                &ctx.init,
                format!("cannot read the microphone settings: {err}"),
            );
        }
    };
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let source_rate = config.sample_rate.0;
    let channels = usize::from(config.channels);
    let (mut producer, consumer) = RingBuffer::<f32>::new(ring_capacity(source_rate));
    let error_stop = Arc::clone(&ctx.stop);
    let device_failed = Arc::new(AtomicBool::new(false));
    let failed = Arc::clone(&device_failed);
    let on_error = move |err: cpal::StreamError| {
        tracing::warn!(error = %err, "microphone stream error");
        failed.store(true, Ordering::Release);
        error_stop.store(true, Ordering::Release);
    };
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _: &_| downmix_to_mono_f32(data, channels, |s| s, &mut producer),
            on_error,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _: &_| {
                downmix_to_mono_f32(data, channels, |s| f32::from(s) / 32_768.0, &mut producer);
            },
            on_error,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _: &_| {
                downmix_to_mono_f32(
                    data,
                    channels,
                    |s| (f32::from(s) - 32_768.0) / 32_768.0,
                    &mut producer,
                );
            },
            on_error,
            None,
        ),
        SampleFormat::I32 => device.build_input_stream(
            &config,
            move |data: &[i32], _: &_| {
                downmix_to_mono_f32(
                    data,
                    channels,
                    |s| (f64::from(s) / 2_147_483_648.0) as f32,
                    &mut producer,
                );
            },
            on_error,
            None,
        ),
        other => {
            return fail(
                &ctx.init,
                format!("unsupported microphone sample format {other:?}"),
            );
        }
    };
    let stream = match stream {
        Ok(stream) => stream,
        Err(err) => return fail(&ctx.init, format!("cannot open the microphone: {err}")),
    };
    if let Err(err) = stream.play() {
        return fail(&ctx.init, format!("cannot start the microphone: {err}"));
    }

    let mut drain = Drain::new(consumer, source_rate, LEVEL_INTERVAL, tap);
    let _ = ctx.init.send(Ok(()));
    let mut end = None;
    while !ctx.stop.load(Ordering::Acquire) {
        if let Some(state) = drain.step(&mut ctx, Instant::now()) {
            end = Some(state);
            break;
        }
        thread::sleep(DRAIN_PERIOD);
    }
    // Close the microphone at once: the OS indicator goes off now.
    drop(stream);
    if end.is_none() && device_failed.load(Ordering::Acquire) {
        end = Some(EndpointState::Endpointed {
            reason: EndpointReason::DeviceError,
        });
    }
    Ok(drain.finish(&mut ctx, end))
}

/// The drain thread's state: the ring buffer's consumer, the resampler, the level meter, the
/// recording buffer and the tap-to-speak endpointer.
struct Drain {
    consumer: Consumer<f32>,
    resampler: LinearResampler,
    meter: LevelMeter,
    pcm: Zeroizing<Vec<u8>>,
    tap: Option<(EndpointFeeder, EndpointCallback)>,
}

impl Drain {
    fn new(
        consumer: Consumer<f32>,
        source_rate_hz: u32,
        level_interval: Duration,
        tap: Option<(EndpointFeeder, EndpointCallback)>,
    ) -> Self {
        Self {
            consumer,
            resampler: LinearResampler::new(source_rate_hz, SAMPLE_RATE_HZ),
            meter: LevelMeter::new(level_interval, Instant::now()),
            // The whole 60 s buffer up front: draining never reallocates.
            pcm: Zeroizing::new(Vec::with_capacity(MAX_PTT_PCM_BYTES)),
            tap,
        }
    }

    /// One pass: drain the ring buffer, report a level if due, answer snapshots and feed the
    /// endpointer. Returns a state when the take must end by itself: its endpoint, or
    /// `MaxDuration` once the buffer is full.
    fn step(&mut self, ctx: &mut CaptureCtx, now: Instant) -> Option<EndpointState> {
        let full = drain_consumer(
            &mut self.consumer,
            &mut self.resampler,
            &mut self.pcm,
            MAX_PTT_PCM_BYTES,
            Some(&mut self.meter),
        );
        if let Some(level) = self.meter.take_if_due(now)
            && let Some(report) = ctx.options.levels.as_mut()
        {
            report(level);
        }
        ctx.serve_snapshots(&self.pcm);
        if let Some((feeder, _)) = self.tap.as_mut()
            && let Some(state) = feeder.feed(&self.pcm)
        {
            return Some(state);
        }
        full.then_some(EndpointState::Endpointed {
            reason: EndpointReason::MaxDuration,
        })
    }

    /// After the stream is closed: the last samples, normalization, and the tap-to-speak event
    /// for a take that ended by itself.
    fn finish(mut self, ctx: &mut CaptureCtx, end: Option<EndpointState>) -> Zeroizing<Vec<u8>> {
        ctx.options.levels = None;
        let _ = drain_consumer(
            &mut self.consumer,
            &mut self.resampler,
            &mut self.pcm,
            MAX_PTT_PCM_BYTES,
            None,
        );
        normalize_pcm16_le_in_place(&mut self.pcm);
        if end.is_some() {
            ctx.ended.store(true, Ordering::Release);
        }
        if let (Some(state), Some((_, on_endpoint))) = (end, self.tap) {
            on_endpoint(EndpointEvent { id: ctx.id, state });
        }
        self.pcm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    fn pcm_of(values: &[i16]) -> Vec<u8> {
        values.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn normalization_lifts_quiet_speech_and_leaves_silence_and_loud_takes() {
        let mut quiet = pcm_of(&[410, -410, 200, -200]);
        normalize_pcm16_le_in_place(&mut quiet);
        assert_eq!(
            samples(&quiet),
            vec![6560, -6560, 3200, -3200],
            "+24 dB cap"
        );
        let mut louder = pcm_of(&[8_192, -4_096]);
        normalize_pcm16_le_in_place(&mut louder);
        assert_eq!(samples(&louder), vec![16_384, -8_192], "to -6 dBFS");
        for untouched in [vec![30_i16, -20, 10, 0], vec![20_000, -15_000], vec![]] {
            let mut pcm = pcm_of(&untouched);
            normalize_pcm16_le_in_place(&mut pcm);
            assert_eq!(samples(&pcm), untouched);
        }
    }

    #[test]
    fn the_resampler_is_identity_at_16_khz() {
        let mut resampler = LinearResampler::new(16_000, SAMPLE_RATE_HZ);
        let mut out = Vec::new();
        assert!(!resampler.push_chunk(&[0.0, 0.5, -0.5, 1.0, -1.0, f32::NAN], &mut out, 64));
        let decoded = samples(&out);
        assert_eq!(decoded.len(), 6);
        assert_eq!(decoded[0], 0);
        assert!((decoded[1] - 16_384).abs() <= 1);
        assert!((decoded[2] + 16_384).abs() <= 1);
        assert_eq!(decoded[3], i16::MAX);
        assert_eq!(decoded[4], -i16::MAX);
        assert_eq!(decoded[5], 0, "non-finite is silence");
    }

    #[test]
    fn the_resampler_downsamples_48_and_44_1_khz_continuously() {
        for (rate, expected) in [(48_000_u32, 16_000_usize), (44_100, 16_000)] {
            let mut resampler = LinearResampler::new(rate, SAMPLE_RATE_HZ);
            let mut out = Vec::new();
            // One second in uneven chunks.
            let input = vec![0.25_f32; rate as usize];
            for chunk in input.chunks(441) {
                resampler.push_chunk(chunk, &mut out, MAX_PTT_PCM_BYTES);
            }
            let n = out.len() / 2;
            assert!(n.abs_diff(expected) <= 2, "{rate}: {n}");
            assert!(samples(&out).iter().all(|v| (v - 8_192).abs() <= 2));
        }
    }

    #[test]
    fn the_resampler_upsamples_8_khz() {
        let mut resampler = LinearResampler::new(8_000, SAMPLE_RATE_HZ);
        let mut out = Vec::new();
        resampler.push_chunk(&[0.0, 0.5, 1.0], &mut out, 64);
        // 0, 0.25, 0.5, 0.75 interpolated between the three inputs.
        let decoded = samples(&out);
        assert_eq!(decoded.len(), 4);
        assert!((decoded[1] - 8_192).abs() <= 1, "{decoded:?}");
        assert!((decoded[3] - 24_575).abs() <= 1, "{decoded:?}");
    }

    #[test]
    fn the_60_s_cap_holds_without_reallocating() {
        let mut resampler = LinearResampler::new(16_000, SAMPLE_RATE_HZ);
        let mut out = Zeroizing::new(Vec::with_capacity(MAX_PTT_PCM_BYTES));
        let capacity = out.capacity();
        let second = vec![0.1_f32; 16_000];
        let hit = (0..70).any(|_| resampler.push_chunk(&second, &mut out, MAX_PTT_PCM_BYTES));
        assert!(hit);
        assert_eq!(out.len(), MAX_PTT_PCM_BYTES);
        assert_eq!(out.capacity(), capacity);
        assert_eq!(MAX_PTT_PCM_BYTES, 1_920_000);
    }

    #[test]
    fn stereo_downmixes_through_the_ring_buffer() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(64);
        downmix_to_mono_f32(
            &[1.0_f32, -1.0, 0.5, 0.5, -0.5, -0.5],
            2,
            |s| s,
            &mut producer,
        );
        let mut resampler = LinearResampler::new(16_000, SAMPLE_RATE_HZ);
        let mut out = Vec::new();
        assert!(!drain_consumer(
            &mut consumer,
            &mut resampler,
            &mut out,
            64,
            None
        ));
        let decoded = samples(&out);
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], 0);
        assert!((decoded[1] - 16_384).abs() <= 1);
        assert!((decoded[2] + 16_384).abs() <= 1);
        // u16 and i16 conversions as the audio callback does them.
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
        downmix_to_mono_f32(
            &[32_768_u16, 65_535, 0],
            1,
            |s| (f32::from(s) - 32_768.0) / 32_768.0,
            &mut producer,
        );
        let mut got = Vec::new();
        while let Ok(v) = consumer.pop() {
            got.push(v);
        }
        assert_eq!(got[0], 0.0);
        assert!(got[1] > 0.999 && got[2] == -1.0, "{got:?}");
    }

    #[test]
    fn non_finite_samples_become_silence_per_channel() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(16);
        downmix_to_mono_f32(
            &[f32::NAN, 0.5, f32::INFINITY, f32::NEG_INFINITY, 0.25, 0.25],
            2,
            |s| s,
            &mut producer,
        );
        downmix_to_mono_f32(&[f32::NAN, 0.5], 1, |s| s, &mut producer);
        let mut got = Vec::new();
        while let Ok(v) = consumer.pop() {
            got.push(v);
        }
        assert_eq!(got, [0.25, 0.0, 0.25, 0.0, 0.5]);
    }

    #[test]
    fn the_ring_buffer_size_is_bounded_whatever_rate_the_driver_reports() {
        assert_eq!(ring_capacity(0), 16_384);
        assert_eq!(ring_capacity(1), 16_384);
        assert_eq!(ring_capacity(48_000), 96_000);
        assert_eq!(ring_capacity(768_000), 1_536_000);
        assert_eq!(ring_capacity(u32::MAX), 1_536_000);
    }

    #[test]
    fn a_full_ring_buffer_drops_rather_than_blocks() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(4);
        downmix_to_mono_f32(&[0.1_f32; 10], 1, |s| s, &mut producer);
        assert_eq!(consumer.slots(), 4);
    }

    #[test]
    fn the_level_meter_reports_bounded_levels_on_schedule() {
        let t0 = Instant::now();
        let mut meter = LevelMeter::new(LEVEL_INTERVAL, t0);
        meter.feed(&[0.5, -0.5, 0.5, -0.5]);
        assert!(meter.take_if_due(t0 + Duration::from_millis(10)).is_none());
        let level = meter.take_if_due(t0 + LEVEL_INTERVAL).expect("due");
        assert!((level.peak - 0.5).abs() < 1e-6);
        assert!(
            (level.level - 0.9).abs() < 0.01,
            "-6 dBFS is 0.9: {level:?}"
        );
        meter.feed(&[f32::NAN, f32::INFINITY, 0.0]);
        let quiet = meter.take_if_due(t0 + LEVEL_INTERVAL * 2).expect("due");
        assert_eq!(
            quiet,
            AudioLevel {
                level: 0.0,
                peak: 0.0
            }
        );
        meter.feed(&[4.0, -4.0]);
        let loud = meter.take_if_due(t0 + LEVEL_INTERVAL * 3).expect("due");
        assert_eq!(
            loud,
            AudioLevel {
                level: 1.0,
                peak: 1.0
            }
        );
        assert_eq!(normalize_rms(1e-9), 0.0);
        assert_eq!(normalize_rms(f32::NAN), 0.0);
    }

    #[test]
    fn bars_follow_the_weights_and_stay_in_range() {
        assert_eq!(
            bar_heights(AudioLevel {
                level: 1.0,
                peak: 1.0
            }),
            BAR_WEIGHTS
        );
        assert_eq!(
            bar_heights(AudioLevel {
                level: 0.0,
                peak: 0.0
            }),
            [0.0; 5]
        );
        assert_eq!(
            bar_heights(AudioLevel {
                level: f32::NAN,
                peak: 0.0
            }),
            [0.0; 5]
        );
        let half = bar_heights(AudioLevel {
            level: 0.5,
            peak: 0.5,
        });
        assert!((half[2] - 0.5).abs() < 1e-6);
        assert!(half[2] > half[1] && half[1] > half[3] && half[0] > half[4]);
    }

    #[test]
    fn pcm16_converts_to_f32() {
        let f = pcm16_le_to_f32(&pcm_of(&[0, 16_384, -32_768]));
        assert_eq!(f.as_slice(), &[0.0, 0.5, -1.0]);
    }

    fn tone_pcm(ms: usize, amplitude: f64) -> Vec<u8> {
        let n = ms * 16;
        let values: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f64 / 16_000.0;
                ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * amplitude * 32_767.0) as i16
            })
            .collect();
        pcm_of(&values)
    }

    #[test]
    fn the_endpoint_feeder_reads_whole_frames_and_stops_at_the_endpoint() {
        let mut feeder = EndpointFeeder::new(SpeechEndpointer::default());
        let mut pcm = tone_pcm(500, 0.3);
        // A partial frame is held back until it is whole.
        assert_eq!(feeder.feed(&pcm[..FRAME_BYTES + 10]), None);
        assert_eq!(feeder.endpointer().total_samples(), FRAME_SAMPLES);
        assert_eq!(feeder.feed(&pcm), None);
        assert_eq!(feeder.endpointer().state(), EndpointState::Speaking);
        pcm.extend(vec![0_u8; 900 * 32]);
        assert_eq!(
            feeder.feed(&pcm),
            Some(EndpointState::Endpointed {
                reason: EndpointReason::Silence
            })
        );
        let fed = feeder.endpointer().total_samples();
        pcm.extend(vec![0_u8; 32_000]);
        assert!(feeder.feed(&pcm).is_some());
        assert_eq!(
            feeder.endpointer().total_samples(),
            fed,
            "nothing after the end"
        );
    }

    /// A fake capture thread: holds `bytes` of audio, answers snapshots until stopped.
    fn fake_capture(bytes: usize) -> CaptureBody {
        Box::new(move |ctx: CaptureCtx| {
            let pcm = Zeroizing::new(vec![7_u8; bytes]);
            let _ = ctx.init.send(Ok(()));
            while !ctx.stop.load(Ordering::Acquire) {
                if let Ok(reply) = ctx.snapshots.recv_timeout(Duration::from_millis(1)) {
                    let _ = reply.try_send(Zeroizing::new(pcm.to_vec()));
                }
            }
            Ok(pcm)
        })
    }

    #[test]
    fn stop_and_cancel_when_idle_do_nothing() {
        let recorder = PttRecorder::new();
        assert!(recorder.stop().expect("stop").is_none());
        recorder.cancel();
        assert!(recorder.stop().expect("stop").is_none());
        assert!(!recorder.is_recording());
    }

    #[test]
    fn a_second_start_while_recording_is_refused() {
        let recorder = PttRecorder::new();
        recorder
            .start_with(CaptureOptions::default(), fake_capture(10))
            .expect("first");
        assert!(
            recorder
                .start_with(CaptureOptions::default(), fake_capture(10))
                .is_err()
        );
        assert!(recorder.stop().expect("stop").is_some());
    }

    #[test]
    fn a_microphone_error_is_reported_and_nothing_is_left_recording() {
        let recorder = PttRecorder::new();
        let err = recorder
            .start_with(
                CaptureOptions::default(),
                Box::new(|ctx: CaptureCtx| fail(&ctx.init, "no microphone".to_owned())),
            )
            .expect_err("fails");
        assert!(matches!(err, VoiceError::Microphone(_)));
        assert!(!recorder.is_recording());
    }

    #[test]
    fn a_late_cancel_never_stops_a_newer_recording() {
        let recorder = PttRecorder::new();
        let first = recorder
            .start_with(CaptureOptions::default(), fake_capture(10))
            .expect("first");
        let through = recorder.request_cancel();
        assert_eq!(through, first);
        recorder.cancel_through(through);
        let second = recorder
            .start_with(CaptureOptions::default(), fake_capture(10))
            .expect("second");
        assert!(second > first);
        // The same late cancel runs again (a duplicate hide event).
        recorder.cancel_through(through);
        let stopped = recorder
            .stop()
            .expect("stop")
            .expect("newer recording survives");
        assert_eq!(stopped.id, second);
        assert_eq!(stopped.pcm.len(), 10);
    }

    #[test]
    fn a_cancel_while_the_microphone_opens_wins() {
        let recorder = Arc::new(PttRecorder::new());
        let (opening_tx, opening_rx) = mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let released = Arc::new(AtomicBool::new(false));
        let released_in = Arc::clone(&released);
        let starter = Arc::clone(&recorder);
        let start = thread::spawn(move || {
            starter.start_with(
                CaptureOptions::default(),
                Box::new(move |ctx: CaptureCtx| {
                    let _ = opening_tx.send(());
                    let _ = proceed_rx.recv();
                    let _ = ctx.init.send(Ok(()));
                    while !ctx.stop.load(Ordering::Acquire) {
                        std::hint::spin_loop();
                    }
                    released_in.store(true, Ordering::Release);
                    Ok(Zeroizing::new(vec![1_u8; 64]))
                }),
            )
        });
        opening_rx.recv().expect("opening");
        let _ = recorder.request_cancel();
        proceed_tx.send(()).expect("proceed");
        assert!(matches!(
            start.join().expect("join"),
            Err(VoiceError::Cancelled)
        ));
        assert!(
            released.load(Ordering::Acquire),
            "the microphone was released"
        );
        assert!(recorder.stop().expect("stop").is_none());
        assert!(recorder.snapshot(0).is_none());
    }

    /// `start_with` and `cancel` race on two threads, hundreds of times. Whatever the
    /// interleaving, no recording is left with its microphone open under a cancel generation that
    /// a finished `cancel` has made stale.
    #[test]
    fn a_racing_cancel_never_leaves_a_stale_microphone_open() {
        for _ in 0..400 {
            let recorder = Arc::new(PttRecorder::new());
            let opened = Arc::new(AtomicU64::new(0));
            let released = Arc::new(AtomicU64::new(0));
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let starter = {
                let recorder = Arc::clone(&recorder);
                let opened = Arc::clone(&opened);
                let released = Arc::clone(&released);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    recorder.start_with(
                        CaptureOptions::default(),
                        Box::new(move |ctx: CaptureCtx| {
                            opened.fetch_add(1, Ordering::SeqCst);
                            let _ = ctx.init.send(Ok(()));
                            while !ctx.stop.load(Ordering::Acquire) {
                                std::hint::spin_loop();
                            }
                            released.fetch_add(1, Ordering::SeqCst);
                            Ok(Zeroizing::new(vec![1_u8; 2]))
                        }),
                    )
                })
            };
            let canceller = {
                let recorder = Arc::clone(&recorder);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    recorder.cancel();
                })
            };
            canceller.join().expect("cancel");
            let started = starter.join().expect("start");
            let still_open = {
                let guard = recorder.active.lock().expect("lock");
                guard.as_ref().map(|active| active.cancel_generation)
            };
            match started {
                Ok(_) => {
                    let generation = still_open.unwrap_or_else(|| {
                        // The cancel stopped it after it started: the microphone was released.
                        assert_eq!(released.load(Ordering::SeqCst), 1, "stopped and released");
                        recorder.cancel_generation()
                    });
                    assert!(
                        !recorder.cancelled_since(generation),
                        "a recording made stale by a finished cancel still holds the microphone"
                    );
                }
                Err(VoiceError::Cancelled) => {
                    assert!(still_open.is_none());
                    assert_eq!(
                        released.load(Ordering::SeqCst),
                        1,
                        "the microphone was released"
                    );
                }
                Err(other) => panic!("unexpected error: {other}"),
            }
            drop(recorder.stop());
            assert_eq!(
                opened.load(Ordering::SeqCst),
                released.load(Ordering::SeqCst),
                "every opened microphone is closed"
            );
        }
    }

    /// The worst interleaving, forced: a whole `start_with` runs between the two atomic steps of
    /// `request_cancel`. The finished cancel must still leave no stale recording holding the
    /// microphone.
    #[test]
    fn a_start_inside_a_cancel_never_leaves_a_stale_microphone_open() {
        let recorder = Arc::new(PttRecorder::new());
        let released = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) = mpsc::channel();
        {
            let recorder_in = Arc::clone(&recorder);
            let released_in = Arc::clone(&released);
            *recorder.cancel_race_hook.lock().expect("hook") = Some(Box::new(move || {
                let starter = thread::spawn(move || {
                    recorder_in.start_with(
                        CaptureOptions::default(),
                        Box::new(move |ctx: CaptureCtx| {
                            let _ = ctx.init.send(Ok(()));
                            while !ctx.stop.load(Ordering::Acquire) {
                                std::hint::spin_loop();
                            }
                            released_in.store(true, Ordering::Release);
                            Ok(Zeroizing::new(vec![1_u8; 2]))
                        }),
                    )
                });
                let _ = result_tx.send(starter.join().expect("start"));
            }));
        }
        recorder.cancel();
        let started = result_rx.recv().expect("the start ran");
        let stale_open = recorder
            .active
            .lock()
            .expect("lock")
            .as_ref()
            .is_some_and(|active| recorder.cancelled_since(active.cancel_generation));
        assert!(!stale_open, "a stale recording holds the microphone");
        if started.is_ok() && !recorder.is_recording() {
            assert!(released.load(Ordering::Acquire), "stopped and released");
        }
        drop(recorder.stop());
    }

    #[test]
    fn audio_taken_before_a_cancel_is_stale() {
        let recorder = PttRecorder::new();
        recorder
            .start_with(CaptureOptions::default(), fake_capture(10))
            .expect("start");
        let stopped = recorder.stop().expect("stop").expect("recording");
        assert!(!recorder.cancelled_since(stopped.cancel_generation));
        recorder.cancel();
        assert!(recorder.cancelled_since(stopped.cancel_generation));
    }

    #[test]
    fn snapshots_copy_the_audio_so_far() {
        let recorder = PttRecorder::new();
        assert!(recorder.snapshot(0).is_none());
        let id = recorder
            .start_with(
                CaptureOptions::default(),
                fake_capture(MIN_PREVIEW_PCM_BYTES),
            )
            .expect("start");
        let snap = recorder.snapshot(MIN_PREVIEW_PCM_BYTES).expect("snapshot");
        assert_eq!(snap.pcm.len(), MIN_PREVIEW_PCM_BYTES);
        assert_eq!(snap.id, id);
        assert!(recorder.is_current(snap.id, snap.cancel_generation));
        assert!(
            recorder.snapshot(MIN_PREVIEW_PCM_BYTES + 1).is_none(),
            "too short"
        );
        recorder.stop().expect("stop").expect("recording");
        assert!(!recorder.is_current(snap.id, snap.cancel_generation));
        assert!(recorder.snapshot(0).is_none());
    }

    fn test_ctx(options: CaptureOptions) -> CaptureCtx {
        let (init, _) = mpsc::sync_channel(1);
        let (_, snapshots) = mpsc::channel();
        CaptureCtx {
            id: 7,
            stop: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(false)),
            init,
            snapshots,
            options,
        }
    }

    fn tone_f32(rate: u32, ms: u32, amplitude: f32) -> Vec<f32> {
        (0..rate * ms / 1_000)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * amplitude)
            .collect()
    }

    #[test]
    fn the_drain_loop_resamples_meters_and_ends_a_tap_to_speak_take() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(200_000);
        // 48 kHz stereo: 400 ms of speech, then 1 s of silence.
        let mut mono = tone_f32(48_000, 400, 0.3);
        mono.extend(vec![0.0; 48_000]);
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s, s]).collect();
        downmix_to_mono_f32(&stereo, 2, |s| s, &mut producer);
        let (tap, endpoints) = TapToSpeak::channel(EndpointerConfig::default());
        let (level_tx, levels) = mpsc::channel();
        let mut ctx = test_ctx(CaptureOptions {
            levels: Some(Box::new(move |level| {
                let _ = level_tx.send(level);
            })),
            tap_to_speak: None,
        });
        let feeder = EndpointFeeder::new(SpeechEndpointer::new(tap.config).expect("valid"));
        let mut drain = Drain::new(
            consumer,
            48_000,
            Duration::ZERO,
            Some((feeder, tap.on_endpoint)),
        );
        let capacity = drain.pcm.capacity();
        let end = drain.step(&mut ctx, Instant::now());
        assert_eq!(
            end,
            Some(EndpointState::Endpointed {
                reason: EndpointReason::Silence
            })
        );
        let level = levels.try_recv().expect("a level");
        assert!(level.level > 0.0 && level.level <= 1.0);
        assert_eq!(drain.pcm.capacity(), capacity, "no reallocation");
        let pcm = drain.finish(&mut ctx, end);
        // 1.4 s at 16 kHz PCM16.
        assert!((pcm.len() / 2).abs_diff(22_400) <= 2, "{}", pcm.len());
        assert!(ctx.ended.load(Ordering::Acquire), "ended before the event");
        let event = endpoints.try_recv().expect("endpoint event");
        assert_eq!(event.id, 7);
        assert_eq!(event.state, end.expect("end"));
        assert!(
            ctx.options.levels.is_none(),
            "no levels after the microphone closed"
        );
    }

    #[test]
    fn a_full_buffer_ends_the_take_and_tap_to_speak_hears_of_it() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(MAX_PTT_SAMPLES + 16_000);
        downmix_to_mono_f32(
            &vec![0.0_f32; MAX_PTT_SAMPLES + 8_000],
            1,
            |s| s,
            &mut producer,
        );
        let mut ctx = test_ctx(CaptureOptions::default());
        // A config that never ends on its own within the buffer.
        let config = EndpointerConfig {
            max_initial_silence_ms: 60_000,
            max_utterance_ms: 60_000,
            ..EndpointerConfig::default()
        };
        let (tap, endpoints) = TapToSpeak::channel(config.clone());
        let feeder = EndpointFeeder::new(SpeechEndpointer::new(config).expect("valid"));
        let mut drain = Drain::new(
            consumer,
            16_000,
            LEVEL_INTERVAL,
            Some((feeder, tap.on_endpoint)),
        );
        let end = drain.step(&mut ctx, Instant::now()).expect("ends");
        let pcm = drain.finish(&mut ctx, Some(end));
        assert_eq!(pcm.len(), MAX_PTT_PCM_BYTES);
        assert!(endpoints.try_recv().expect("event").state.is_terminal());
    }

    #[test]
    fn an_invalid_tap_to_speak_config_is_refused_before_the_microphone_opens() {
        let recorder = PttRecorder::new();
        let (tap, _) = TapToSpeak::channel(EndpointerConfig {
            min_speech_ms: 0,
            ..EndpointerConfig::default()
        });
        let options = CaptureOptions {
            levels: None,
            tap_to_speak: Some(tap),
        };
        let opened = Arc::new(AtomicBool::new(false));
        let opened_in = Arc::clone(&opened);
        let result = recorder.start_with(
            options,
            Box::new(move |_ctx: CaptureCtx| {
                opened_in.store(true, Ordering::Release);
                Ok(Zeroizing::new(Vec::new()))
            }),
        );
        assert!(matches!(result, Err(VoiceError::InvalidConfig(_))));
        assert!(!opened.load(Ordering::Acquire));
    }

    #[test]
    fn a_cancel_before_stop_marks_the_take_stale_even_if_its_cleanup_is_late() {
        let recorder = PttRecorder::new();
        recorder
            .start_with(CaptureOptions::default(), fake_capture(10))
            .expect("start");
        // A hide event requests a cancel; its blocking half has not run yet.
        let _through = recorder.request_cancel();
        assert!(
            recorder
                .snapshot(0)
                .is_none_or(|snap| recorder.cancelled_since(snap.cancel_generation))
        );
        // The key is released first.
        let stopped = recorder.stop().expect("stop").expect("audio");
        assert!(recorder.cancelled_since(stopped.cancel_generation));
    }

    #[test]
    fn a_new_take_can_start_as_soon_as_the_old_one_reports_its_end() {
        let recorder = PttRecorder::new();
        let (ended_tx, ended_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        recorder
            .start_with(
                CaptureOptions::default(),
                Box::new(move |ctx: CaptureCtx| {
                    let _ = ctx.init.send(Ok(()));
                    ctx.ended.store(true, Ordering::Release);
                    let _ = ended_tx.send(());
                    // Still finishing up when the next take is requested.
                    let _ = release_rx.recv_timeout(Duration::from_millis(200));
                    Ok(Zeroizing::new(Vec::new()))
                }),
            )
            .expect("first");
        ended_rx.recv().expect("ended");
        assert!(!recorder.is_recording());
        let _ = release_tx.try_send(());
        recorder
            .start_with(CaptureOptions::default(), fake_capture(4))
            .expect("second starts");
        recorder.cancel();
    }

    #[test]
    fn a_take_that_ended_by_itself_is_collected_and_a_new_one_starts() {
        let recorder = PttRecorder::new();
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let id = recorder
            .start_with(
                CaptureOptions::default(),
                Box::new(move |ctx: CaptureCtx| {
                    let _ = ctx.init.send(Ok(()));
                    let _ = done_tx.send(());
                    Ok(Zeroizing::new(vec![1_u8; 8]))
                }),
            )
            .expect("start");
        done_rx.recv().expect("ended");
        let stopped = recorder.stop().expect("stop").expect("audio");
        assert_eq!((stopped.id, stopped.pcm.len()), (id, 8));
        recorder
            .start_with(CaptureOptions::default(), fake_capture(4))
            .expect("restart");
        recorder.cancel();
        assert!(!recorder.is_recording());
    }
}
