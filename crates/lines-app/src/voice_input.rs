//! Voice input in the Commands menu (Settings › General › Voice), on `lines_voice`.
//!
//! - **Push-to-talk:** with Commands open and nothing typed, holding Space records; releasing it
//!   stops the microphone at once and transcribes. **Tap-to-speak** (Alt+V in Commands, its Mic
//!   button, the "Commands: voice input" command) records until the speaker pauses
//!   (`lines_voice::EndpointerConfig::default`), or until Mic, Enter or Space ends it early.
//! - **Never an order by itself:** a finished take only fills the query, which is then read
//!   exactly as typed words are (`WindowView::palette_retyped`): the ticket card or the
//!   matching command row shows, and Enter (stage, run) or Ctrl+Enter (send) is still the
//!   trader's. Enter and Ctrl+Enter do nothing while a take records or transcribes.
//! - **The microphone is open only while a take records:** Esc, closing Commands (any way),
//!   the window deactivating or hiding, and dropping the palette all cancel the take
//!   ([`PaletteVoice`]'s `Drop`), and audio from a cancelled take is never transcribed. Every
//!   start, stop and cancel bumps the take's generation: an answer for an older one is dropped.
//! - **Engines:** the offline Parakeet pack (installed only on request, SHA-256 verified, from
//!   Settings › General › Voice), or a speech server on this machine (loopback only). Both run
//!   on `lines_voice`'s own threads; the UI never waits for a model.
//!
//! Audio stays in RAM in wiped buffers (`lines_voice`), and nothing here logs a transcript.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use lines_voice::endpoint::{EndpointState, EndpointerConfig};
use lines_voice::install::{HttpsArtifactSource, InstallError, VoicePins};
use lines_voice::ptt::{AudioLevel, CaptureOptions, EndpointEvent, TapToSpeak};
use lines_voice::stt::LocalHttpSttConfig;
use lines_voice::{PttRecorder, VoiceLayout, VoiceWorker};
use serde::{Deserialize, Serialize};

/// Settings › General › Voice › Engine.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    /// NVIDIA Parakeet TDT 0.6B on the CPU, from the opt-in voice pack.
    #[default]
    Parakeet,
    /// An OpenAI-compatible speech server on this machine (`voice_http_url`).
    LocalHttp,
    Off,
}

impl VoiceMode {
    pub const ALL: [VoiceMode; 3] = [VoiceMode::Parakeet, VoiceMode::LocalHttp, VoiceMode::Off];
    pub const LABELS: [&'static str; 3] = ["Offline (Parakeet 0.6B)", "Local HTTP", "Off"];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn is_default(&self) -> bool {
        *self == VoiceMode::Parakeet
    }
}

/// The speech server asked when settings name none.
pub const DEFAULT_HTTP_URL: &str = "http://127.0.0.1:8080";
/// The model name sent when settings name none.
pub const DEFAULT_HTTP_MODEL: &str = "whisper-1";
/// The longest server URL or model name a setting takes.
pub const MAX_FIELD: usize = 200;
/// How often the level bars refresh while a take records (and only then).
pub const LEVEL_TICK: Duration = lines_voice::ptt::LEVEL_INTERVAL;
/// How often a live preview is asked for while a take records (one at a time).
pub const PREVIEW_EVERY: Duration = Duration::from_millis(1300);

/// The speech server URL in force.
pub fn http_url(s: &crate::picker::Settings) -> &str {
    s.voice_http_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(DEFAULT_HTTP_URL)
}

/// The speech server model in force.
pub fn http_model(s: &crate::picker::Settings) -> &str {
    s.voice_http_model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(DEFAULT_HTTP_MODEL)
}

/// Why a speech server URL is refused, in a setting's words (never the URL), or `None`.
pub fn url_problem(url: &str) -> Option<&'static str> {
    lines_voice::stt::validate_stt_endpoint(url)
        .err()
        .map(|_| "Loopback only: http:// on 127.0.0.1, [::1] or localhost")
}

// ---- the process-wide parts ----------------------------------------------------------------

/// The build's own voice pack (`Extensions::with_voice_dir`).
static FALLBACK: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Screenshots: no microphone, no pack read from disk, no install.
static FROZEN: AtomicBool = AtomicBool::new(false);

/// Register the build's own voice pack (once, at startup).
pub fn set_fallback_dir(dir: Option<PathBuf>) {
    let _ = FALLBACK.set(dir);
}

fn fallback_dir() -> Option<&'static Path> {
    FALLBACK.get().and_then(Option::as_deref)
}

/// Screenshot mode: voice states come from fixtures only.
pub fn freeze() {
    FROZEN.store(true, Ordering::Release);
}

pub fn frozen() -> bool {
    FROZEN.load(Ordering::Acquire)
}

/// The one recorder: one microphone, whichever window records.
pub fn recorder() -> Arc<PttRecorder> {
    static R: OnceLock<Arc<PttRecorder>> = OnceLock::new();
    R.get_or_init(|| Arc::new(PttRecorder::new())).clone()
}

/// The voice pack in use, if one is found (cached for a moment: Settings reads it each frame).
pub fn pack_dir() -> Option<PathBuf> {
    if frozen() {
        return None;
    }
    static FOUND: Mutex<Option<(Instant, Option<PathBuf>)>> = Mutex::new(None);
    let mut found = FOUND.lock().ok()?;
    if PACK_SEEN.swap(false, Ordering::AcqRel) {
        *found = None;
    }
    if let Some((at, dir)) = found.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return dir.clone();
    }
    let dir = lines_voice::discover_voice_dir_with_fallback(
        crate::data_dir::root().as_deref(),
        fallback_dir(),
    );
    *found = Some((Instant::now(), dir.clone()));
    dir
}

/// Take generations: one counter for the app's life, so an answer for a take in an earlier
/// Commands never matches a take in a later one.
fn next_generation() -> u64 {
    static G: AtomicU64 = AtomicU64::new(0);
    G.fetch_add(1, Ordering::Relaxed) + 1
}

/// The engine chosen in settings, as last set (`note_mode`): a finished install loads the
/// model only while Offline is still chosen.
static MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Settings › General › Voice › Voice input changed (or was read).
pub fn note_mode(mode: VoiceMode) {
    MODE.store(mode.index() as u8, Ordering::Release);
}

/// Set when an install finishes: the next [`pack_dir`] looks again.
static PACK_SEEN: AtomicBool = AtomicBool::new(false);

/// What speech-to-text runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineKey {
    Parakeet(PathBuf),
    Http { url: String, model: String },
}

/// Whether voice input can start now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Off,
    Ready(EngineKey),
    /// Offline is chosen and no verified pack is found.
    NotInstalled,
    /// The speech server's URL is refused.
    BadUrl(&'static str),
}

pub fn readiness(s: &crate::picker::Settings) -> Readiness {
    note_mode(s.voice_mode);
    match s.voice_mode {
        VoiceMode::Off => Readiness::Off,
        VoiceMode::Parakeet => match pack_dir() {
            Some(dir) => Readiness::Ready(EngineKey::Parakeet(dir)),
            None => Readiness::NotInstalled,
        },
        VoiceMode::LocalHttp => {
            let url = http_url(s);
            match url_problem(url) {
                Some(why) => Readiness::BadUrl(why),
                None => Readiness::Ready(EngineKey::Http {
                    url: url.to_owned(),
                    model: http_model(s).to_owned(),
                }),
            }
        }
    }
}

/// The worker for `key`, built on first use (its engine loads on the worker's own thread) and
/// rebuilt when the engine settings change or a pack is installed.
pub fn worker(key: &EngineKey) -> Result<Arc<VoiceWorker>, String> {
    let mut slot = WORKER
        .lock()
        .map_err(|_| "voice worker lock poisoned".to_owned())?;
    if let Some((k, w)) = slot.as_ref()
        && k == key
    {
        return Ok(w.clone());
    }
    let w = Arc::new(spawn_worker(key.clone()).map_err(|e| e.to_string())?);
    *slot = Some((key.clone(), w.clone()));
    Ok(w)
}

/// The worker failed (its engine didn't load, or stopped): the next take builds a new one.
pub fn forget_worker(failed: &Arc<VoiceWorker>) {
    if let Ok(mut slot) = WORKER.lock()
        && slot.as_ref().is_some_and(|(_, w)| Arc::ptr_eq(w, failed))
    {
        *slot = None;
    }
}

static WORKER: Mutex<Option<(EngineKey, Arc<VoiceWorker>)>> = Mutex::new(None);

fn spawn_worker(key: EngineKey) -> lines_voice::VoiceResult<VoiceWorker> {
    VoiceWorker::spawn(Box::new(move || {
        let engine: Box<dyn lines_voice::VoiceEngine> = match key {
            EngineKey::Parakeet(dir) => {
                Box::new(lines_voice::ParakeetStt::load(&VoiceLayout::new(dir))?)
            }
            EngineKey::Http { url, model } => Box::new(lines_voice::LocalHttpStt::new(
                &LocalHttpSttConfig::new(url, model),
            )?),
        };
        Ok(engine)
    }))
}

// ---- the voice pack ------------------------------------------------------------------------

struct Install {
    cancel: Option<Arc<AtomicBool>>,
    failed: Option<String>,
}

static INSTALL: Mutex<Install> = Mutex::new(Install {
    cancel: None,
    failed: None,
});
static DONE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);

/// Settings › General › Voice › Voice model, as its status line says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackStatus {
    Ready,
    NotInstalled {
        mb: u64,
    },
    Downloading {
        done_mb: u64,
        total_mb: u64,
    },
    Failed(String),
    /// No data folder to install into.
    NoFolder,
    /// No pinned runtime for this platform.
    Unsupported,
}

impl PackStatus {
    pub fn text(&self) -> String {
        match self {
            PackStatus::Ready => "Ready (offline Parakeet 0.6B)".to_owned(),
            PackStatus::NotInstalled { mb } => {
                format!("Not installed (~{mb} MB, SHA-256 verified)")
            }
            PackStatus::Downloading { done_mb, total_mb } => {
                format!("Downloading… {done_mb} / {total_mb} MB")
            }
            PackStatus::Failed(why) => format!("Download failed: {why}"),
            PackStatus::NoFolder => "No data folder: set one in Settings › Data folder".to_owned(),
            PackStatus::Unsupported => "Not available on this platform".to_owned(),
        }
    }

    /// Whether Download voice model applies.
    pub fn can_download(&self) -> bool {
        matches!(
            self,
            PackStatus::NotInstalled { .. } | PackStatus::Failed(_)
        )
    }
}

fn mb(bytes: u64) -> u64 {
    (bytes + 500_000) / 1_000_000
}

/// The pack's status now.
pub fn pack_status() -> PackStatus {
    let Some(pins) = VoicePins::official() else {
        return PackStatus::Unsupported;
    };
    if let Ok(i) = INSTALL.lock() {
        if i.cancel.is_some() {
            return PackStatus::Downloading {
                done_mb: mb(DONE.load(Ordering::Acquire)),
                total_mb: mb(TOTAL.load(Ordering::Acquire).max(pins.total_bytes())),
            };
        }
        if let Some(why) = &i.failed {
            return PackStatus::Failed(why.clone());
        }
    }
    if pack_dir().is_some() {
        return PackStatus::Ready;
    }
    if !frozen() && crate::data_dir::root().is_none() {
        return PackStatus::NoFolder;
    }
    PackStatus::NotInstalled {
        mb: mb(pins.total_bytes()),
    }
}

/// Whether an install is running.
pub fn installing() -> bool {
    INSTALL.lock().is_ok_and(|i| i.cancel.is_some())
}

/// Download voice model: installs the official pack into `<data folder>/voice` on a thread of
/// its own. Only ever called from the trader's press (never at startup, in tests or
/// screenshots). Once installed, the worker is rebuilt on the pack and starts loading it.
pub fn start_install() -> Result<(), String> {
    if frozen() {
        return Err("not in screenshots".to_owned());
    }
    let pins = VoicePins::official().ok_or_else(|| PackStatus::Unsupported.text())?;
    let dir = crate::data_dir::root()
        .ok_or_else(|| PackStatus::NoFolder.text())?
        .join("voice");
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut i = INSTALL
            .lock()
            .map_err(|_| "install lock poisoned".to_owned())?;
        if i.cancel.is_some() {
            return Ok(());
        }
        i.cancel = Some(cancel.clone());
        i.failed = None;
    }
    DONE.store(0, Ordering::Release);
    TOTAL.store(pins.total_bytes(), Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("lines-voice-install".to_owned())
        .spawn(move || {
            let result = lines_voice::install::install_voice_pack(
                &dir,
                &pins,
                &HttpsArtifactSource::default(),
                &cancel,
                &mut |p| {
                    DONE.store(p.downloaded_bytes, Ordering::Release);
                    TOTAL.store(p.total_bytes, Ordering::Release);
                },
            );
            let failed = match &result {
                Ok(_) | Err(InstallError::Cancelled) => None,
                Err(e) => Some(e.to_string()),
            };
            if let Ok(mut i) = INSTALL.lock() {
                i.cancel = None;
                i.failed = failed;
            }
            PACK_SEEN.store(true, Ordering::Release);
            // Ready without a restart: the worker loads the new pack on its own thread (only
            // while Offline is still the engine chosen).
            if let Ok(layout) = result
                && MODE.load(Ordering::Acquire) == VoiceMode::Parakeet.index() as u8
            {
                let _ = worker(&EngineKey::Parakeet(layout.root().to_path_buf()));
            }
        });
    if let Err(e) = spawned {
        if let Ok(mut i) = INSTALL.lock() {
            i.cancel = None;
            i.failed = Some(e.to_string());
        }
        return Err(e.to_string());
    }
    Ok(())
}

/// Cancel a running install (its staged files are removed).
pub fn cancel_install() {
    if let Ok(i) = INSTALL.lock()
        && let Some(c) = &i.cancel
    {
        c.store(true, Ordering::Release);
    }
}

// ---- a take in the Commands menu -----------------------------------------------------------

/// How a take ends.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Take {
    /// Hold Space: releasing it stops.
    Ptt,
    /// Tap: a pause stops it (or Mic, Enter, Space).
    Tap,
}

impl Take {
    pub fn hint(self) -> &'static str {
        match self {
            Take::Ptt => "Listening — release Space to finish",
            Take::Tap => "Listening — pause to finish",
        }
    }
}

/// What Commands' voice line shows.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// A line in Commands: "No speech detected", a microphone or engine problem, or "Voice
    /// model not installed" (`settings`: with Voice settings beside it).
    Notice {
        text: String,
        settings: bool,
    },
    /// The microphone is opening (off the UI thread). `stop`: released or stopped before it
    /// opened (`Some(raw)`), so the take stops as soon as it does.
    Starting {
        take: Take,
        stop: Option<bool>,
    },
    Recording {
        take: Take,
        id: u64,
        /// The live preview, tidied.
        preview: Option<String>,
        /// A preview is being transcribed (one at a time).
        previewing: bool,
        last_preview: Instant,
    },
    Transcribing {
        take: Take,
    },
}

/// Commands' voice state. Dropping it (Commands closing, any way) cancels a take: the
/// microphone closes and nothing recorded is transcribed.
pub struct PaletteVoice {
    pub phase: Phase,
    /// Bumped by every start, stop and cancel: answers for an older one are dropped.
    pub generation: u64,
    recorder: Arc<PttRecorder>,
    worker: Option<Arc<VoiceWorker>>,
    /// The latest level (`f32` bits), written by the capture thread.
    level: Arc<AtomicU32>,
    /// A tap-to-speak take's end, set by the capture thread.
    endpoint: Arc<Mutex<Option<EndpointEvent>>>,
    /// Screenshots: fixed bars.
    fixed_level: Option<f32>,
    /// When a take's words last filled the query (no key typed since): Enter on a command row
    /// waits [`crate::palette_order::AI_SETTLE`] after it, like a spoken ticket.
    arrived: Option<Instant>,
}

impl Default for PaletteVoice {
    fn default() -> Self {
        Self::with_recorder(recorder())
    }
}

impl PaletteVoice {
    pub fn with_recorder(recorder: Arc<PttRecorder>) -> Self {
        PaletteVoice {
            phase: Phase::Idle,
            generation: 0,
            recorder,
            worker: None,
            level: Arc::new(AtomicU32::new(0)),
            endpoint: Arc::new(Mutex::new(None)),
            fixed_level: None,
            arrived: None,
        }
    }

    /// A take's words just filled the query (after `palette_set_query`).
    pub fn delivered(&mut self, now: Instant) {
        self.arrived = Some(now);
    }

    /// Why Enter on a command row must wait at `now`: a take's words filled the query less
    /// than [`crate::palette_order::AI_SETTLE`] ago and nothing was typed since.
    pub fn settling(&self, now: Instant) -> Option<&'static str> {
        let at = self.arrived?;
        (now.saturating_duration_since(at) < crate::palette_order::AI_SETTLE)
            .then_some(WORDS_JUST_ARRIVED)
    }

    /// A take is opening, recording or transcribing.
    pub fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting { .. } | Phase::Recording { .. } | Phase::Transcribing { .. }
        )
    }

    /// The take recording (or opening the microphone).
    pub fn recording(&self) -> Option<Take> {
        match self.phase {
            Phase::Starting { take, .. } | Phase::Recording { take, .. } => Some(take),
            _ => None,
        }
    }

    pub fn recorder(&self) -> &Arc<PttRecorder> {
        &self.recorder
    }

    pub fn worker(&self) -> Option<&Arc<VoiceWorker>> {
        self.worker.as_ref()
    }

    /// The five bar heights (`0..=1`).
    pub fn bars(&self) -> [f32; 5] {
        let level = self
            .fixed_level
            .unwrap_or_else(|| f32::from_bits(self.level.load(Ordering::Acquire)));
        lines_voice::ptt::bar_heights(AudioLevel { level, peak: level })
    }

    /// Begin a take on `worker`: the phase is Starting until the microphone opens. Returns the
    /// generation and what to start the recorder with.
    pub fn begin(&mut self, take: Take, worker: Arc<VoiceWorker>) -> (u64, CaptureOptions) {
        self.generation = next_generation();
        self.worker = Some(worker);
        self.level.store(0, Ordering::Release);
        if let Ok(mut e) = self.endpoint.lock() {
            *e = None;
        }
        self.phase = Phase::Starting { take, stop: None };
        let level = self.level.clone();
        let levels: lines_voice::ptt::LevelCallback = Box::new(move |l: AudioLevel| {
            level.store(l.level.to_bits(), Ordering::Release);
        });
        let tap_to_speak = (take == Take::Tap).then(|| {
            let slot = self.endpoint.clone();
            TapToSpeak {
                config: EndpointerConfig::default(),
                on_endpoint: Box::new(move |ev: EndpointEvent| {
                    if let Ok(mut e) = slot.lock() {
                        *e = Some(ev);
                    }
                }),
            }
        });
        (
            self.generation,
            CaptureOptions {
                levels: Some(levels),
                tap_to_speak,
            },
        )
    }

    /// The microphone opened (or didn't) for take `generation`. `Ok(true)`: recording now;
    /// `Ok(false)`: a stale take (the caller closes it); `Err`: shown.
    pub fn opened(&mut self, generation: u64, result: Result<u64, String>) -> Opened {
        if generation != self.generation {
            return Opened::Stale;
        }
        let Phase::Starting { take, stop } = self.phase else {
            return Opened::Stale;
        };
        match result {
            Ok(id) => {
                self.phase = Phase::Recording {
                    take,
                    id,
                    preview: None,
                    previewing: false,
                    last_preview: Instant::now(),
                };
                match stop {
                    Some(raw) => Opened::StopNow(raw),
                    None => Opened::Recording,
                }
            }
            Err(e) => {
                self.phase = problem(e);
                Opened::Failed
            }
        }
    }

    /// A tap-to-speak take's end, if the capture thread reported it.
    pub fn take_endpoint(&self) -> Option<EndpointState> {
        let Phase::Recording { id, .. } = self.phase else {
            return None;
        };
        let mut e = self.endpoint.lock().ok()?;
        match *e {
            Some(ev) if ev.id == id => e.take().map(|ev| ev.state),
            _ => None,
        }
    }

    /// Stop recording (Space released, Mic, Enter, Space in a tap, a pause): the phase is
    /// Transcribing, or (still opening) the stop waits for the microphone. `None`: nothing to
    /// stop now.
    pub fn request_stop(&mut self, raw: bool) -> Option<u64> {
        match &mut self.phase {
            Phase::Starting { stop, .. } => {
                *stop = Some(raw);
                None
            }
            Phase::Recording { take, .. } => {
                self.phase = Phase::Transcribing { take: *take };
                Some(self.generation)
            }
            _ => None,
        }
    }

    /// A take that ended with nobody speaking: the microphone is closed (by the caller) and
    /// the query stays as it was.
    pub fn no_speech(&mut self) {
        self.generation = next_generation();
        self.phase = notice_no_speech();
        self.drop_audio();
    }

    /// Cancel any take now: the microphone closes, previews and the transcription are
    /// dropped, the line is cleared.
    pub fn cancel(&mut self) {
        let busy = self.busy();
        self.generation = next_generation();
        self.phase = Phase::Idle;
        if busy {
            self.drop_audio();
        }
    }

    /// The query was edited by hand: a take still listening or transcribing is cancelled (its
    /// words would overwrite the typing), and a notice no longer applies.
    pub fn edited(&mut self) {
        self.arrived = None;
        if self.busy() || matches!(self.phase, Phase::Notice { .. }) {
            self.cancel();
        }
    }

    /// Close the microphone (off the UI thread: closing may wait for a device opening) and
    /// drop the worker's queued work.
    fn drop_audio(&self) {
        let through = self.recorder.request_cancel();
        let rec = self.recorder.clone();
        let spawned = std::thread::Builder::new()
            .name("lines-voice-cancel".to_owned())
            .spawn(move || rec.cancel_through(through));
        if spawned.is_err() {
            self.recorder.cancel_through(through);
        }
        if let Some(w) = &self.worker {
            w.cancel();
        }
    }

    /// The transcription for take `generation` arrived: what Commands does with it, or `None`
    /// when the take was cancelled or superseded since (it never changes the query then).
    pub fn finished(
        &mut self,
        generation: u64,
        result: Result<String, String>,
        raw: bool,
    ) -> Option<Done> {
        if generation != self.generation || !matches!(self.phase, Phase::Transcribing { .. }) {
            return None;
        }
        self.generation = next_generation();
        match result {
            Ok(text) => match outcome(&text, raw) {
                Done::Query(q) => {
                    self.phase = Phase::Idle;
                    Some(Done::Query(q))
                }
                Done::NoSpeech => {
                    self.phase = notice_no_speech();
                    Some(Done::NoSpeech)
                }
            },
            Err(e) => {
                self.phase = problem(e);
                Some(Done::NoSpeech)
            }
        }
    }

    /// A live preview for take `generation` arrived (dropped once it has ended).
    pub fn previewed(&mut self, generation: u64, text: Option<String>) {
        if generation != self.generation {
            return;
        }
        if let Phase::Recording {
            preview,
            previewing,
            ..
        } = &mut self.phase
        {
            *previewing = false;
            if let Some(t) = text.as_deref().and_then(lines_voice::tidy_trading_command) {
                *preview = Some(spoken_levels(&t));
            }
        }
    }

    /// Whether a preview is due now: marks it asked.
    pub fn preview_due(&mut self) -> bool {
        match &mut self.phase {
            Phase::Recording {
                previewing,
                last_preview,
                ..
            } if !*previewing && last_preview.elapsed() >= PREVIEW_EVERY => {
                *previewing = true;
                *last_preview = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Screenshots: a line shown with nothing recording.
    pub fn notice(phase: Phase) -> Self {
        let mut v = PaletteVoice::with_recorder(recorder());
        v.phase = phase;
        v
    }

    /// Screenshots: a take shown recording, with fixed bars and a preview; no microphone.
    pub fn fixture(take: Take, level: f32, preview: Option<&str>) -> Self {
        let mut v = PaletteVoice::with_recorder(recorder());
        v.fixed_level = Some(level);
        v.phase = Phase::Recording {
            take,
            id: 0,
            preview: preview.map(str::to_owned),
            previewing: false,
            last_preview: Instant::now(),
        };
        v
    }
}

impl Drop for PaletteVoice {
    fn drop(&mut self) {
        // A fixture never opened a microphone.
        if self.busy() && self.fixed_level.is_none() {
            self.drop_audio();
        }
    }
}

/// A spoken ticket just filled the query: stamp it, so Enter and Ctrl+Enter wait
/// [`crate::palette_order::AI_SETTLE`] before acting on it (`palette_order::settling`).
pub fn stamp_arrival(order: &mut Option<Box<crate::palette_order::TypedOrder>>, now: Instant) {
    if let Some(o) = order.as_mut()
        && o.intent.is_ok()
    {
        o.arrived = Some(now);
    }
}

/// Enter on a command row a take's words ranked first, before they have been seen.
pub const WORDS_JUST_ARRIVED: &str =
    "the spoken words just changed: check the command, then press again";

/// What says a take failed: nothing for a cancel (the trader asked for it), else the problem.
fn problem(e: String) -> Phase {
    if e == CANCELLED {
        Phase::Idle
    } else {
        Phase::Notice {
            text: e,
            settings: false,
        }
    }
}

/// How a cancelled take's failure reads (`VoiceError::Cancelled`).
pub const CANCELLED: &str = "cancelled";

fn notice_no_speech() -> Phase {
    Phase::Notice {
        text: NO_SPEECH.to_owned(),
        settings: false,
    }
}

/// Said when a take heard nothing.
pub const NO_SPEECH: &str = "No speech detected";
/// Said when Offline is chosen and no pack is installed.
pub const NOT_INSTALLED: &str = "Voice model not installed";

/// What Commands' opening states start with: the take's outcome only ever fills the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
    /// Put these words in the query and read them as typed (nothing is staged, sent or run).
    Query(String),
    /// Nothing usable was heard: the query stays as it was.
    NoSpeech,
}

/// A transcript as Commands takes it: tidied for trading (`raw`, Shift held: only cleaned up),
/// or nothing heard.
pub fn outcome(transcript: &str, raw: bool) -> Done {
    let tidy = if raw {
        lines_voice::tidy_transcript(transcript)
    } else {
        lines_voice::tidy_trading_command(transcript).map(|t| spoken_levels(&t))
    };
    match tidy.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
        Some(t) => Done::Query(t),
        None => Done::NoSpeech,
    }
}

/// A trading transcript with the registered level sources' spoken terms written as their
/// labels ("plus half risk interval" → "+0.5 RI": `chart_refs::rewrite_spoken_terms`). The
/// order words read either form the same; this only makes the query read as the chart does.
fn spoken_levels(text: &str) -> String {
    crate::chart_refs::rewrite_spoken_terms(text, &crate::chart_refs::registered_terms())
}

/// What the microphone opening means for the take.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    Recording,
    /// Released (or stopped) while it opened: stop now, `raw` as asked.
    StopNow(bool),
    Failed,
    /// Cancelled or superseded while it opened: close it.
    Stale,
}

/// A key in Commands while voice input is on (`mode` not Off), before the menu's own keys.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum VoiceKey {
    /// Start push-to-talk.
    StartPtt,
    /// Start tap-to-speak, or stop it (Alt+V).
    Toggle,
    /// Stop the take and transcribe what was heard.
    Stop,
    /// Cancel the take (Esc).
    Cancel,
    /// Swallowed: a held Space repeating, or Enter and Ctrl+Enter while a take is busy (never
    /// a stage or a send on words still being heard).
    Swallow,
    /// Not voice's: the menu's own handling.
    Pass,
}

/// `k` (`held`: a repeat) in Commands: `on` voice input not Off, `empty` nothing typed,
/// `recording` the take recording now, `busy` a take recording or transcribing.
pub fn voice_key(
    k: &gpui::Keystroke,
    held: bool,
    on: bool,
    empty: bool,
    recording: Option<Take>,
    busy: bool,
) -> VoiceKey {
    let m = k.modifiers;
    let plain = !m.control && !m.alt && !m.shift && !m.platform && !m.function;
    let alt_v = k.key == "v" && m.alt && !m.control && !m.platform && !m.function;
    match k.key.as_str() {
        "escape" if busy => VoiceKey::Cancel,
        // Enter (Ctrl+Enter too) ends a recording early, as words: never a stage or a send.
        "enter" if recording.is_some() && !held => VoiceKey::Stop,
        "enter" if busy => VoiceKey::Swallow,
        // Shift+Space stops with the words as said; a held Space only repeats.
        "space" if recording.is_some() && held => VoiceKey::Swallow,
        "space" if recording == Some(Take::Tap) && !m.control && !m.alt && !m.platform => {
            VoiceKey::Stop
        }
        "space" if recording == Some(Take::Ptt) => VoiceKey::Swallow,
        "space" if busy => VoiceKey::Swallow,
        "space" if on && empty && plain && !held => VoiceKey::StartPtt,
        // Space held after a press that couldn't start (no voice model): no spaces typed.
        "space" if on && empty && plain && held => VoiceKey::Swallow,
        // Alt+V starts a tap, or ends one; never while push-to-talk holds or a take
        // transcribes.
        _ if alt_v && held => VoiceKey::Swallow,
        _ if alt_v && on && (recording == Some(Take::Tap) || !busy) => VoiceKey::Toggle,
        _ if alt_v && busy => VoiceKey::Swallow,
        _ => VoiceKey::Pass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(s: &'static str) -> gpui::Keystroke {
        gpui::Keystroke::parse(s).unwrap()
    }

    #[test]
    fn settings_have_three_engines_offline_first() {
        assert_eq!(VoiceMode::default(), VoiceMode::Parakeet);
        assert_eq!(VoiceMode::LABELS[0], "Offline (Parakeet 0.6B)");
        for (i, m) in VoiceMode::ALL.iter().enumerate() {
            assert_eq!(m.index(), i);
        }
        // Saved as words, so a newer build's value never shifts an index.
        assert_eq!(
            serde_json::to_string(&VoiceMode::LocalHttp).unwrap(),
            "\"local_http\""
        );
        let s = crate::picker::Settings::default();
        assert_eq!(http_url(&s), DEFAULT_HTTP_URL);
        assert_eq!(http_model(&s), DEFAULT_HTTP_MODEL);
    }

    #[test]
    fn only_loopback_speech_servers_are_taken() {
        assert_eq!(url_problem("http://127.0.0.1:8080"), None);
        assert_eq!(url_problem("http://localhost:9000/"), None);
        assert_eq!(url_problem("http://[::1]:8080"), None);
        for bad in [
            "http://example.com:8080",
            "https://127.0.0.1:8080",
            "http://10.0.0.2:8080",
            "http://user@127.0.0.1:8080",
            "",
        ] {
            assert!(url_problem(bad).is_some(), "{bad}");
        }
        let mut s = crate::picker::Settings {
            voice_mode: VoiceMode::LocalHttp,
            voice_http_url: Some("http://192.168.1.5:8080".into()),
            ..Default::default()
        };
        assert!(matches!(readiness(&s), Readiness::BadUrl(_)));
        s.voice_http_url = Some("http://127.0.0.1:9999".into());
        s.voice_http_model = Some("tiny".into());
        assert_eq!(
            readiness(&s),
            Readiness::Ready(EngineKey::Http {
                url: "http://127.0.0.1:9999".into(),
                model: "tiny".into()
            })
        );
        s.voice_mode = VoiceMode::Off;
        assert_eq!(readiness(&s), Readiness::Off);
    }

    #[test]
    fn a_transcript_only_ever_fills_the_query() {
        // Trading words are normalized; the result is a query, never an order sent or a
        // command run (`Done` has nothing else).
        assert_eq!(
            outcome("buy two m e s at seventy seven hundred", false),
            Done::Query("buy 2 MES at 7700".into())
        );
        // Shift: cleaned up, not normalized.
        assert!(
            matches!(outcome("um hide the dom", true), Done::Query(q) if q.starts_with("Hide"))
        );
        assert_eq!(outcome("", false), Done::NoSpeech);
        assert_eq!(outcome("  um uh  ", false), Done::NoSpeech);
    }

    #[test]
    fn voice_keys_never_stage_or_send() {
        let on = true;
        // Hold Space with nothing typed: push-to-talk.
        assert_eq!(
            voice_key(&k("space"), false, on, true, None, false),
            VoiceKey::StartPtt
        );
        // Typed words: Space is a space.
        assert_eq!(
            voice_key(&k("space"), false, on, false, None, false),
            VoiceKey::Pass
        );
        // Off: Space is the menu's.
        assert_eq!(
            voice_key(&k("space"), false, false, true, None, false),
            VoiceKey::Pass
        );
        // A modifier: not push-to-talk.
        assert_eq!(
            voice_key(&k("shift-space"), false, on, true, None, false),
            VoiceKey::Pass
        );
        // A held Space repeating never types a space into the query.
        let ptt = Some(Take::Ptt);
        assert_eq!(
            voice_key(&k("space"), true, on, true, ptt, true),
            VoiceKey::Swallow
        );
        assert_eq!(
            voice_key(&k("space"), false, on, true, ptt, true),
            VoiceKey::Swallow
        );
        // Tap: Space, Enter and Alt+V stop early.
        let tap = Some(Take::Tap);
        assert_eq!(
            voice_key(&k("space"), false, on, true, tap, true),
            VoiceKey::Stop
        );
        assert_eq!(
            voice_key(&k("enter"), false, on, true, tap, true),
            VoiceKey::Stop
        );
        assert_eq!(
            voice_key(&k("alt-v"), false, on, true, tap, true),
            VoiceKey::Toggle
        );
        assert_eq!(
            voice_key(&k("alt-v"), false, on, true, None, false),
            VoiceKey::Toggle
        );
        // Ctrl+Enter while recording stops the take: it never sends.
        assert_eq!(
            voice_key(&k("ctrl-enter"), false, on, false, tap, true),
            VoiceKey::Stop
        );
        // While transcribing, Enter and Ctrl+Enter do nothing (no stage, no send of the old
        // words), and a repeat never acts.
        for key in ["enter", "ctrl-enter", "cmd-enter"] {
            assert_eq!(
                voice_key(&k(key), false, on, false, None, true),
                VoiceKey::Swallow
            );
            assert_eq!(
                voice_key(&k(key), true, on, false, tap, true),
                VoiceKey::Swallow
            );
        }
        // Esc cancels a busy take; otherwise it is the menu's (it closes).
        assert_eq!(
            voice_key(&k("escape"), false, on, true, tap, true),
            VoiceKey::Cancel
        );
        assert_eq!(
            voice_key(&k("escape"), false, on, true, None, true),
            VoiceKey::Cancel
        );
        assert_eq!(
            voice_key(&k("escape"), false, on, true, None, false),
            VoiceKey::Pass
        );
        // Idle, Enter is the menu's own (stage or run, as the trader chose).
        assert_eq!(
            voice_key(&k("enter"), false, on, false, None, false),
            VoiceKey::Pass
        );
    }

    /// A fake microphone: opens at once, records nothing, ends when stopped.
    fn fake_start(rec: &PttRecorder, options: CaptureOptions) -> u64 {
        rec.start_with(
            options,
            Box::new(|ctx: lines_voice::ptt::CaptureCtx| {
                let _ = ctx.init.send(Ok(()));
                while !ctx.stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(Default::default())
            }),
        )
        .unwrap()
    }

    fn idle_worker() -> Arc<VoiceWorker> {
        Arc::new(
            VoiceWorker::spawn(Box::new(
                || -> lines_voice::VoiceResult<Box<dyn lines_voice::VoiceEngine>> {
                    Err(lines_voice::VoiceError::Missing("test".into()))
                },
            ))
            .unwrap(),
        )
    }

    fn wait_closed(rec: &PttRecorder) {
        // The cancel finishes on its own thread: bounded, never a wall-clock assertion.
        for _ in 0..5000 {
            if !rec.is_recording() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the microphone stayed open");
    }

    #[test]
    fn closing_commands_closes_the_microphone() {
        let rec = Arc::new(PttRecorder::new());
        let mut v = PaletteVoice::with_recorder(rec.clone());
        let (generation, options) = v.begin(Take::Ptt, idle_worker());
        let id = fake_start(&rec, options);
        assert_eq!(v.opened(generation, Ok(id)), Opened::Recording);
        assert!(rec.is_recording());
        drop(v);
        wait_closed(&rec);
    }

    #[test]
    fn esc_cancels_and_late_answers_are_dropped() {
        let rec = Arc::new(PttRecorder::new());
        let mut v = PaletteVoice::with_recorder(rec.clone());
        let (generation, options) = v.begin(Take::Tap, idle_worker());
        let id = fake_start(&rec, options);
        v.opened(generation, Ok(id));
        let stopping = v.request_stop(false).unwrap();
        v.cancel();
        assert_eq!(v.phase, Phase::Idle);
        wait_closed(&rec);
        // The cancelled take's transcription arrives late: the query is never touched.
        assert_eq!(v.finished(stopping, Ok("buy 1 mes".into()), false), None);
        assert_eq!(v.phase, Phase::Idle);
        // A newer take's answer is taken; an older one's is not.
        let (g2, options) = v.begin(Take::Tap, idle_worker());
        assert!(g2 > stopping, "generations only grow");
        let id2 = fake_start(&rec, options);
        v.opened(g2, Ok(id2));
        let s2 = v.request_stop(false).unwrap();
        assert_eq!(v.finished(stopping, Ok("sell".into()), false), None);
        assert_eq!(
            v.finished(s2, Ok("sell one m e s at market".into()), false),
            Some(Done::Query("sell 1 MES at market".into()))
        );
        rec.cancel();
    }

    #[test]
    fn a_take_released_while_the_microphone_opens_stops_once_it_does() {
        let rec = Arc::new(PttRecorder::new());
        let mut v = PaletteVoice::with_recorder(rec.clone());
        let (generation, options) = v.begin(Take::Ptt, idle_worker());
        assert_eq!(v.request_stop(true), None);
        let id = fake_start(&rec, options);
        assert_eq!(v.opened(generation, Ok(id)), Opened::StopNow(true));
        // A stale opening (cancelled meanwhile) is reported so the caller closes it.
        v.cancel();
        assert_eq!(v.opened(generation, Ok(id)), Opened::Stale);
        wait_closed(&rec);
    }

    #[test]
    fn nothing_heard_keeps_the_query() {
        let rec = Arc::new(PttRecorder::new());
        let mut v = PaletteVoice::with_recorder(rec.clone());
        let (generation, options) = v.begin(Take::Tap, idle_worker());
        let id = fake_start(&rec, options);
        v.opened(generation, Ok(id));
        let g = v.request_stop(false).unwrap();
        assert_eq!(v.finished(g, Ok("uh".into()), false), Some(Done::NoSpeech));
        assert_eq!(
            v.phase,
            Phase::Notice {
                text: NO_SPEECH.into(),
                settings: false
            }
        );
        rec.cancel();
    }

    #[test]
    fn the_pack_status_reads_as_its_words() {
        assert_eq!(PackStatus::Ready.text(), "Ready (offline Parakeet 0.6B)");
        assert_eq!(
            PackStatus::NotInstalled { mb: 680 }.text(),
            "Not installed (~680 MB, SHA-256 verified)"
        );
        assert_eq!(
            PackStatus::Downloading {
                done_mb: 12,
                total_mb: 680
            }
            .text(),
            "Downloading… 12 / 680 MB"
        );
        assert!(PackStatus::NotInstalled { mb: 1 }.can_download());
        assert!(!PackStatus::Ready.can_download());
        assert_eq!(mb(680_400_000), 680);
    }

    #[test]
    fn the_bars_follow_the_level() {
        let v = PaletteVoice::fixture(Take::Ptt, 1.0, None);
        assert_eq!(v.bars(), lines_voice::BAR_WEIGHTS);
        let quiet = PaletteVoice::fixture(Take::Tap, 0.0, None);
        assert_eq!(quiet.bars(), [0.0; 5]);
    }

    #[test]
    fn a_take_in_an_earlier_commands_never_answers_a_later_one() {
        let rec = Arc::new(PttRecorder::new());
        let mut a = PaletteVoice::with_recorder(rec.clone());
        let (ga, options) = a.begin(Take::Ptt, idle_worker());
        let id = fake_start(&rec, options);
        a.opened(ga, Ok(id));
        let stopping_a = a.request_stop(false).unwrap();
        drop(a);
        wait_closed(&rec);
        // A new Commands, a new take, also transcribing.
        let mut b = PaletteVoice::with_recorder(rec.clone());
        let (gb, options) = b.begin(Take::Ptt, idle_worker());
        let id = fake_start(&rec, options);
        b.opened(gb, Ok(id));
        let stopping_b = b.request_stop(false).unwrap();
        assert_ne!(stopping_a, stopping_b);
        // A's late answer (words or its cancel) never lands in B.
        assert_eq!(b.finished(stopping_a, Ok("buy 50 mes".into()), false), None);
        assert_eq!(b.finished(stopping_a, Err(CANCELLED.into()), false), None);
        assert_eq!(b.phase, Phase::Transcribing { take: Take::Ptt });
        // A cancel's failure shows nothing.
        assert_eq!(
            b.finished(stopping_b, Err(CANCELLED.into()), false),
            Some(Done::NoSpeech)
        );
        assert_eq!(b.phase, Phase::Idle);
        rec.cancel();
    }

    #[test]
    fn a_held_space_that_could_not_start_types_nothing() {
        assert_eq!(
            voice_key(&k("space"), true, true, true, None, false),
            VoiceKey::Swallow
        );
        // Off: Space is the menu's, held or not.
        assert_eq!(
            voice_key(&k("space"), true, false, true, None, false),
            VoiceKey::Pass
        );
    }

    #[test]
    fn typing_during_a_take_cancels_it_and_its_words_never_land() {
        let rec = Arc::new(PttRecorder::new());
        let mut v = PaletteVoice::with_recorder(rec.clone());
        let (g, options) = v.begin(Take::Ptt, idle_worker());
        let id = fake_start(&rec, options);
        v.opened(g, Ok(id));
        let stopping = v.request_stop(false).unwrap();
        // A key typed while it transcribes: the take is gone, the typing stays.
        v.edited();
        assert_eq!(v.phase, Phase::Idle);
        assert_eq!(v.finished(stopping, Ok("sell 3 es".into()), false), None);
        wait_closed(&rec);
        // A notice clears on typing; idle stays idle.
        v.phase = notice_no_speech();
        v.edited();
        assert_eq!(v.phase, Phase::Idle);
        v.edited();
        assert_eq!(v.phase, Phase::Idle);
    }

    #[test]
    fn a_spoken_ticket_waits_before_enter_acts_on_it() {
        use crate::palette_order::{AI_SETTLE, TypedOrder, VOICE_JUST_ARRIVED, settling};
        let Done::Query(q) = outcome("Buy two MES at market.", false) else {
            panic!("a ticket");
        };
        let crate::order_intent::Reflex::Parsed(p) = crate::order_intent::parse(&q) else {
            panic!("{q} parses");
        };
        let mut order = Some(Box::new(TypedOrder {
            intent: Ok(p),
            from_ai: false,
            unclear: false,
            arrived: None,
        }));
        let now = Instant::now();
        stamp_arrival(&mut order, now);
        let typed = order.as_deref().unwrap();
        assert_eq!(settling(typed, now), Some(VOICE_JUST_ARRIVED));
        assert_eq!(
            settling(typed, now + AI_SETTLE / 2),
            Some(VOICE_JUST_ARRIVED)
        );
        assert_eq!(settling(typed, now + AI_SETTLE), None);
        // A refusal card has nothing to wait for; it is never stamped.
        let mut refused = Some(Box::new(TypedOrder {
            intent: Err("not an order".into()),
            from_ai: false,
            unclear: false,
            arrived: None,
        }));
        stamp_arrival(&mut refused, now);
        assert_eq!(refused.unwrap().arrived, None);
    }

    #[test]
    fn spoken_words_settle_before_enter_runs_a_command_row() {
        use crate::palette_order::AI_SETTLE;
        const VOICE_JUST_ARRIVED: &str = WORDS_JUST_ARRIVED;
        let mut v = PaletteVoice::with_recorder(Arc::new(PttRecorder::new()));
        let now = Instant::now();
        assert_eq!(v.settling(now), None);
        v.delivered(now);
        assert_eq!(v.settling(now), Some(VOICE_JUST_ARRIVED));
        assert_eq!(v.settling(now + AI_SETTLE / 2), Some(VOICE_JUST_ARRIVED));
        assert_eq!(v.settling(now + AI_SETTLE), None);
        // Typing since: the row was chosen by hand.
        v.delivered(now);
        v.edited();
        assert_eq!(v.settling(now), None);
    }
}
