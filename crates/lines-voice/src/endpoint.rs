//! Adaptive speech endpointer for tap-to-speak.
//!
//! A small state machine over 16 kHz mono frames (20 ms, [`FRAME_SAMPLES`], is the intended
//! size). It waits for sustained speech above an ambient noise floor it keeps learning, then ends
//! the utterance after a run of trailing silence, at a hard length cap, or, when nobody speaks,
//! after an initial timeout. The floor is an exponential moving average of non-speech frames, so a
//! steady PC fan or HVAC hum raises the bar instead of holding the microphone open.

use crate::{SAMPLE_RATE_HZ, VoiceError, VoiceResult};

/// Intended frame size at 16 kHz: 20 ms.
pub const FRAME_SAMPLES: usize = 320;
/// Sustained speech needed before an utterance starts.
pub const DEFAULT_MIN_SPEECH_MS: u64 = 180;
/// Trailing silence that ends an utterance.
pub const DEFAULT_TRAILING_SILENCE_MS: u64 = 850;
/// Longest utterance before it is cut.
pub const DEFAULT_MAX_UTTERANCE_MS: u64 = 55_000;
/// How long to wait for speech to start at all.
pub const DEFAULT_MAX_INITIAL_SILENCE_MS: u64 = 8_000;
/// Upper bound for every duration setting (the capture buffer holds 60 s).
pub const HARD_MAX_MS: u64 = 60_000;

/// Quiet-room floor for speech, in normalized RMS.
const DEFAULT_MIN_RMS: f64 = 0.015;
/// Speech must be this many times louder than the noise floor to start an utterance.
const DEFAULT_SPEECH_MULTIPLIER: f64 = 2.5;
/// Added to the scaled floor so near-zero floors do not trigger on breath.
const ENTER_MARGIN: f64 = 0.008;
/// Lower multiplier used while speaking, so quiet consonants do not count as silence.
const EXIT_MULTIPLIER: f64 = 1.8;
const EXIT_MARGIN: f64 = 0.004;
/// A first frame louder than this is taken as speech, not ambient noise.
const INITIAL_NOISE_CEILING: f64 = 0.08;
/// The floor follows falling noise quickly and rising noise slowly.
const ALPHA_DOWN: f64 = 0.15;
const ALPHA_UP: f64 = 0.05;

/// Why an utterance ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointReason {
    /// Trailing silence reached `trailing_silence_ms`.
    Silence,
    /// The utterance reached `max_utterance_ms`.
    MaxDuration,
    /// The caller stopped it ([`SpeechEndpointer::client_stop`]).
    ClientStop,
    /// The microphone failed mid-take (set by the capture thread, not the endpointer).
    DeviceError,
}

/// State of a [`SpeechEndpointer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    /// Waiting for `min_speech_ms` of sustained speech.
    WaitingForSpeech,
    /// Speech started; watching for trailing silence and the length cap.
    Speaking,
    /// The utterance is over and ready to transcribe.
    Endpointed { reason: EndpointReason },
    /// Nobody spoke within `max_initial_silence_ms`.
    NoSpeechTimeout,
}

impl EndpointState {
    /// Whether no further frames can change the state.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Endpointed { .. } | Self::NoSpeechTimeout)
    }
}

/// Settings for a [`SpeechEndpointer`].
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointerConfig {
    /// Sustained speech before an utterance starts.
    pub min_speech_ms: u64,
    /// Trailing silence that ends an utterance.
    pub trailing_silence_ms: u64,
    /// Longest utterance.
    pub max_utterance_ms: u64,
    /// Longest wait for speech to start.
    pub max_initial_silence_ms: u64,
    /// Quiet-room speech floor, normalized RMS in `(0, 1]`.
    pub min_rms_threshold: f64,
    /// How far above the noise floor speech must be, in `[1, 20]`.
    pub speech_multiplier: f64,
}

impl Default for EndpointerConfig {
    fn default() -> Self {
        Self {
            min_speech_ms: DEFAULT_MIN_SPEECH_MS,
            trailing_silence_ms: DEFAULT_TRAILING_SILENCE_MS,
            max_utterance_ms: DEFAULT_MAX_UTTERANCE_MS,
            max_initial_silence_ms: DEFAULT_MAX_INITIAL_SILENCE_MS,
            min_rms_threshold: DEFAULT_MIN_RMS,
            speech_multiplier: DEFAULT_SPEECH_MULTIPLIER,
        }
    }
}

impl EndpointerConfig {
    /// Checks every bound.
    pub fn validate(&self) -> VoiceResult<()> {
        let bad = |what: String| Err(VoiceError::InvalidConfig(what));
        if self.max_utterance_ms == 0 || self.max_utterance_ms > HARD_MAX_MS {
            return bad(format!("max_utterance_ms must be 1..={HARD_MAX_MS}"));
        }
        if self.min_speech_ms == 0 || self.min_speech_ms > self.max_utterance_ms {
            return bad("min_speech_ms must be 1..=max_utterance_ms".to_owned());
        }
        for (name, value) in [
            ("trailing_silence_ms", self.trailing_silence_ms),
            ("max_initial_silence_ms", self.max_initial_silence_ms),
        ] {
            if value == 0 || value > HARD_MAX_MS {
                return bad(format!("{name} must be 1..={HARD_MAX_MS}"));
            }
        }
        if !(self.min_rms_threshold.is_finite()
            && self.min_rms_threshold > 0.0
            && self.min_rms_threshold <= 1.0)
        {
            return bad("min_rms_threshold must be in (0, 1]".to_owned());
        }
        if !(self.speech_multiplier.is_finite() && (1.0..=20.0).contains(&self.speech_multiplier)) {
            return bad("speech_multiplier must be in [1, 20]".to_owned());
        }
        Ok(())
    }
}

/// Samples at 16 kHz in `ms` milliseconds.
#[must_use]
pub const fn ms_to_samples(ms: u64) -> usize {
    (ms.saturating_mul(SAMPLE_RATE_HZ as u64) / 1_000) as usize
}

/// Streaming endpointer with an adaptive noise floor.
///
/// - `WaitingForSpeech` → `Speaking` after `min_speech_ms` of continuous above-threshold frames.
/// - `WaitingForSpeech` → `NoSpeechTimeout` after `max_initial_silence_ms` without that.
/// - `Speaking` → `Endpointed(Silence)` after `trailing_silence_ms` below the hold threshold.
/// - `Speaking` → `Endpointed(MaxDuration)` at `max_utterance_ms` of audio in total.
/// - Any live state → `Endpointed(ClientStop)` on [`Self::client_stop`].
#[derive(Debug, Clone)]
pub struct SpeechEndpointer {
    config: EndpointerConfig,
    state: EndpointState,
    min_speech: usize,
    trailing_limit: usize,
    max_utterance: usize,
    max_initial_silence: usize,
    noise_floor: Option<f64>,
    onset: usize,
    trailing: usize,
    total: usize,
    spoke: bool,
}

impl Default for SpeechEndpointer {
    fn default() -> Self {
        Self::from_valid(EndpointerConfig::default())
    }
}

impl SpeechEndpointer {
    /// A new endpointer, after checking `config`.
    pub fn new(config: EndpointerConfig) -> VoiceResult<Self> {
        config.validate()?;
        Ok(Self::from_valid(config))
    }

    fn from_valid(config: EndpointerConfig) -> Self {
        Self {
            min_speech: ms_to_samples(config.min_speech_ms),
            trailing_limit: ms_to_samples(config.trailing_silence_ms),
            max_utterance: ms_to_samples(config.max_utterance_ms),
            max_initial_silence: ms_to_samples(config.max_initial_silence_ms),
            config,
            state: EndpointState::WaitingForSpeech,
            noise_floor: None,
            onset: 0,
            trailing: 0,
            total: 0,
            spoke: false,
        }
    }

    #[must_use]
    pub const fn state(&self) -> EndpointState {
        self.state
    }

    #[must_use]
    pub const fn config(&self) -> &EndpointerConfig {
        &self.config
    }

    /// The current ambient noise floor (normalized RMS).
    #[must_use]
    pub fn noise_floor_rms(&self) -> f64 {
        self.noise_floor.unwrap_or(0.0)
    }

    /// Samples seen since construction or [`Self::reset`].
    #[must_use]
    pub const fn total_samples(&self) -> usize {
        self.total
    }

    /// Whether speech started in this utterance.
    #[must_use]
    pub const fn speech_detected(&self) -> bool {
        self.spoke
    }

    /// Back to `WaitingForSpeech`, forgetting the noise floor.
    pub fn reset(&mut self) {
        self.state = EndpointState::WaitingForSpeech;
        self.noise_floor = None;
        self.onset = 0;
        self.trailing = 0;
        self.total = 0;
        self.spoke = false;
    }

    /// Ends a live utterance at the caller's request.
    pub fn client_stop(&mut self) -> EndpointState {
        if !self.state.is_terminal() {
            self.state = EndpointState::Endpointed {
                reason: EndpointReason::ClientStop,
            };
        }
        self.state
    }

    /// Feeds one 16 kHz mono PCM16 frame.
    pub fn push_i16(&mut self, frame: &[i16]) -> EndpointState {
        if frame.is_empty() || self.state.is_terminal() {
            return self.state;
        }
        let sum: f64 = frame
            .iter()
            .map(|&s| {
                let x = f64::from(s) / 32_768.0;
                x * x
            })
            .sum();
        self.advance(Some((sum / frame.len() as f64).sqrt()), frame.len())
    }

    /// Feeds one 16 kHz mono `f32` frame in `[-1, 1]`. A frame with a non-finite sample counts as
    /// non-speech and never moves the noise floor.
    pub fn push_f32(&mut self, frame: &[f32]) -> EndpointState {
        if frame.is_empty() || self.state.is_terminal() {
            return self.state;
        }
        let mut sum = 0.0_f64;
        let mut finite = true;
        for &s in frame {
            if !s.is_finite() {
                finite = false;
                break;
            }
            let x = f64::from(s).clamp(-1.0, 1.0);
            sum += x * x;
        }
        let rms = finite.then(|| (sum / frame.len() as f64).sqrt());
        self.advance(rms, frame.len())
    }

    fn enter_threshold(&self, floor: f64) -> f64 {
        (floor * self.config.speech_multiplier + ENTER_MARGIN).max(self.config.min_rms_threshold)
    }

    fn exit_threshold(&self, floor: f64) -> f64 {
        let ratio = (self.config.speech_multiplier * (EXIT_MULTIPLIER / DEFAULT_SPEECH_MULTIPLIER))
            .max(1.2);
        (floor * ratio + EXIT_MARGIN).max(self.config.min_rms_threshold * 0.7)
    }

    fn update_floor(&mut self, rms: f64, allow_up: bool) {
        let floor = match self.noise_floor {
            None if rms <= INITIAL_NOISE_CEILING => rms,
            // Loud speech from the first frame: keep a quiet-room floor so it still counts.
            None => self.config.min_rms_threshold,
            Some(prev) if rms < prev => prev * (1.0 - ALPHA_DOWN) + rms * ALPHA_DOWN,
            Some(prev) if allow_up => prev * (1.0 - ALPHA_UP) + rms * ALPHA_UP,
            Some(prev) => prev,
        };
        if floor.is_finite() {
            self.noise_floor = Some(floor.clamp(0.0, 1.0));
        }
    }

    fn advance(&mut self, rms: Option<f64>, samples: usize) -> EndpointState {
        self.total = self.total.saturating_add(samples);
        if self.noise_floor.is_none()
            && let Some(level) = rms
        {
            self.update_floor(level, true);
        }
        let floor = self.noise_floor.unwrap_or(self.config.min_rms_threshold);
        match self.state {
            EndpointState::WaitingForSpeech => {
                if rms.is_some_and(|level| level >= self.enter_threshold(floor)) {
                    self.onset = self.onset.saturating_add(samples);
                    if self.onset >= self.min_speech {
                        self.spoke = true;
                        self.state = if self.total >= self.max_utterance {
                            EndpointState::Endpointed {
                                reason: EndpointReason::MaxDuration,
                            }
                        } else {
                            EndpointState::Speaking
                        };
                        self.trailing = 0;
                    }
                } else {
                    self.onset = 0;
                    if let Some(level) = rms {
                        self.update_floor(level, true);
                    }
                    if self.total >= self.max_initial_silence || self.total >= self.max_utterance {
                        self.state = EndpointState::NoSpeechTimeout;
                    }
                }
            }
            EndpointState::Speaking => {
                if self.total >= self.max_utterance {
                    self.state = EndpointState::Endpointed {
                        reason: EndpointReason::MaxDuration,
                    };
                } else if rms.is_some_and(|level| level >= self.exit_threshold(floor)) {
                    self.trailing = 0;
                } else {
                    if let Some(level) = rms {
                        self.update_floor(level, false);
                    }
                    self.trailing = self.trailing.saturating_add(samples);
                    if self.trailing >= self.trailing_limit {
                        self.state = EndpointState::Endpointed {
                            reason: EndpointReason::Silence,
                        };
                    }
                }
            }
            EndpointState::Endpointed { .. } | EndpointState::NoSpeechTimeout => {}
        }
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: u64, amplitude: f64, freq_hz: f64) -> Vec<i16> {
        (0..ms_to_samples(ms))
            .map(|i| {
                let t = i as f64 / f64::from(SAMPLE_RATE_HZ);
                let v = (2.0 * std::f64::consts::PI * freq_hz * t).sin() * amplitude;
                (v * 32_767.0).round() as i16
            })
            .collect()
    }

    fn silence(ms: u64) -> Vec<i16> {
        vec![0; ms_to_samples(ms)]
    }

    fn feed(ep: &mut SpeechEndpointer, pcm: &[i16]) -> Vec<EndpointState> {
        pcm.chunks(FRAME_SAMPLES).map(|f| ep.push_i16(f)).collect()
    }

    const SILENCE_END: EndpointState = EndpointState::Endpointed {
        reason: EndpointReason::Silence,
    };

    #[test]
    fn steady_fan_hum_never_starts_speech_and_times_out() {
        let mut ep = SpeechEndpointer::default();
        let states = feed(&mut ep, &tone(7_000, 0.06, 60.0));
        assert!(
            states.iter().all(|&s| s == EndpointState::WaitingForSpeech),
            "{states:?}"
        );
        assert!(ep.noise_floor_rms() > 0.035);
        feed(&mut ep, &tone(1_500, 0.06, 60.0));
        assert_eq!(ep.state(), EndpointState::NoSpeechTimeout);
        assert!(!ep.speech_detected());
    }

    #[test]
    fn speech_over_hum_ends_when_only_hum_is_left() {
        let mut ep = SpeechEndpointer::default();
        feed(&mut ep, &tone(500, 0.05, 60.0));
        assert_eq!(ep.state(), EndpointState::WaitingForSpeech);
        feed(&mut ep, &tone(600, 0.35, 440.0));
        assert_eq!(ep.state(), EndpointState::Speaking);
        feed(&mut ep, &tone(900, 0.05, 60.0));
        assert_eq!(ep.state(), SILENCE_END);
        assert!(ep.speech_detected());
    }

    #[test]
    fn trailing_silence_cut_is_850_ms() {
        let mut ep = SpeechEndpointer::default();
        feed(&mut ep, &tone(500, 0.3, 440.0));
        assert_eq!(ep.state(), EndpointState::Speaking);
        feed(&mut ep, &silence(820));
        assert_eq!(ep.state(), EndpointState::Speaking);
        feed(&mut ep, &silence(40));
        assert_eq!(ep.state(), SILENCE_END);
    }

    #[test]
    fn a_short_cough_is_not_speech() {
        let mut ep = SpeechEndpointer::default();
        feed(&mut ep, &silence(200));
        feed(&mut ep, &tone(100, 0.5, 800.0));
        feed(&mut ep, &silence(500));
        assert_eq!(ep.state(), EndpointState::WaitingForSpeech);
        assert!(!ep.speech_detected());
        feed(&mut ep, &tone(300, 0.35, 440.0));
        assert_eq!(ep.state(), EndpointState::Speaking);
    }

    #[test]
    fn the_utterance_is_cut_at_its_length_cap() {
        let mut ep = SpeechEndpointer::default();
        let frame = tone(20, 0.3, 440.0);
        for _ in 0..2_749 {
            ep.push_i16(&frame);
        }
        assert_eq!(ep.state(), EndpointState::Speaking);
        ep.push_i16(&frame);
        assert_eq!(
            ep.state(),
            EndpointState::Endpointed {
                reason: EndpointReason::MaxDuration
            }
        );
    }

    #[test]
    fn nobody_speaking_times_out_at_8_s() {
        let mut ep = SpeechEndpointer::default();
        feed(&mut ep, &silence(7_980));
        assert_eq!(ep.state(), EndpointState::WaitingForSpeech);
        feed(&mut ep, &silence(20));
        assert_eq!(ep.state(), EndpointState::NoSpeechTimeout);
        assert!(ep.state().is_terminal());
    }

    #[test]
    fn client_stop_ends_and_reset_restarts() {
        let mut ep = SpeechEndpointer::default();
        feed(&mut ep, &tone(300, 0.3, 440.0));
        let stopped = EndpointState::Endpointed {
            reason: EndpointReason::ClientStop,
        };
        assert_eq!(ep.client_stop(), stopped);
        assert_eq!(ep.push_i16(&silence(1_000)), stopped, "terminal");
        ep.reset();
        assert_eq!(ep.state(), EndpointState::WaitingForSpeech);
        assert_eq!(ep.total_samples(), 0);
        assert_eq!(ep.noise_floor_rms(), 0.0);
    }

    #[test]
    fn garbage_frames_never_panic_or_poison_the_floor() {
        let mut ep = SpeechEndpointer::default();
        assert_eq!(ep.push_i16(&[]), EndpointState::WaitingForSpeech);
        assert_eq!(ep.push_f32(&[]), EndpointState::WaitingForSpeech);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                ep.push_f32(&[bad; FRAME_SAMPLES]),
                EndpointState::WaitingForSpeech
            );
        }
        assert!(ep.noise_floor_rms().is_finite());
        for _ in 0..5 {
            ep.push_i16(&[i16::MIN; FRAME_SAMPLES]);
            ep.push_i16(&[i16::MAX; FRAME_SAMPLES]);
        }
        assert_eq!(ep.state(), EndpointState::Speaking);
        assert!(ep.noise_floor_rms().is_finite());
    }

    #[test]
    fn f32_frames_drive_the_same_machine() {
        let mut ep = SpeechEndpointer::default();
        let speech: Vec<f32> = tone(400, 0.3, 440.0)
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();
        for frame in speech.chunks(FRAME_SAMPLES) {
            ep.push_f32(frame);
        }
        assert_eq!(ep.state(), EndpointState::Speaking);
        for _ in 0..43 {
            ep.push_f32(&[0.0; FRAME_SAMPLES]);
        }
        assert_eq!(ep.state(), SILENCE_END);
    }

    #[test]
    fn bad_settings_are_refused() {
        assert!(EndpointerConfig::default().validate().is_ok());
        for bad in [
            EndpointerConfig {
                max_utterance_ms: HARD_MAX_MS + 1,
                ..EndpointerConfig::default()
            },
            EndpointerConfig {
                min_speech_ms: 0,
                ..EndpointerConfig::default()
            },
            EndpointerConfig {
                trailing_silence_ms: 0,
                ..EndpointerConfig::default()
            },
            EndpointerConfig {
                min_rms_threshold: f64::NAN,
                ..EndpointerConfig::default()
            },
            EndpointerConfig {
                speech_multiplier: 0.5,
                ..EndpointerConfig::default()
            },
        ] {
            assert!(SpeechEndpointer::new(bad).is_err());
        }
    }
}
