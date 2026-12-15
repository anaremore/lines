//! Voice input for Lines, with no GPUI dependency.
//!
//! - [`ptt`]: open-on-press, drop-on-release microphone capture into a zeroizing RAM buffer
//!   (16 kHz mono PCM16), with level metering, live snapshots and an optional tap-to-speak
//!   endpoint.
//! - [`endpoint`]: an adaptive speech endpointer over 16 kHz mono frames.
//! - [`tidy`]: deterministic transcript clean-up, and a trading normalizer that turns spoken
//!   symbols, quantities and prices into the text Lines' command palette expects.
//! - [`stt`]: speech-to-text engines (offline Parakeet on a dynamically loaded ONNX Runtime, or a
//!   local OpenAI-compatible HTTP server on loopback) and [`stt::VoiceWorker`], which runs them
//!   off the UI thread.
//! - [`install`]: the opt-in installer for the pinned, SHA-256-verified Parakeet voice pack. It
//!   never runs unless called.
//!
//! Audio never touches disk: every buffer holding it is a [`zeroize::Zeroizing`] vector.

#![forbid(unsafe_code)]

pub mod endpoint;
pub mod install;
pub mod layout;
pub mod ptt;
pub mod stt;
pub mod tidy;

pub use endpoint::{EndpointReason, EndpointState, EndpointerConfig, SpeechEndpointer};
pub use layout::VoiceLayout;
pub use ptt::{AudioLevel, BAR_WEIGHTS, LevelMeter, PttRecorder};
pub use stt::{
    LocalHttpStt, ParakeetStt, VoiceEngine, VoiceWorker, discover_voice_dir,
    discover_voice_dir_with_fallback,
};
pub use tidy::{tidy_trading_command, tidy_transcript};

/// The sample rate every engine here takes: 16 kHz mono.
pub const SAMPLE_RATE_HZ: u32 = 16_000;

/// Everything that can go wrong in this crate. Messages never quote audio, transcripts, server
/// answers or full URLs.
#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    /// A setting is out of range or malformed.
    #[error("invalid voice setting: {0}")]
    InvalidConfig(String),
    /// The microphone could not be opened or failed.
    #[error("microphone: {0}")]
    Microphone(String),
    /// A model file or the runtime library is missing.
    #[error("missing {0}")]
    Missing(String),
    /// ONNX Runtime could not be loaded or a session could not be built.
    #[error("speech runtime: {0}")]
    Runtime(String),
    /// Inference or a transcription request failed.
    #[error("speech-to-text: {0}")]
    Transcription(String),
    /// The work was cancelled or superseded by a newer request.
    #[error("cancelled")]
    Cancelled,
    /// A file could not be read or written.
    #[error("disk: {0}")]
    Io(#[from] std::io::Error),
}

impl VoiceError {
    pub(crate) fn transcription(err: impl std::fmt::Display) -> Self {
        Self::Transcription(err.to_string())
    }
}

/// Result alias for this crate.
pub type VoiceResult<T> = Result<T, VoiceError>;
