//! Speech-to-text.
//!
//! Two engines behind [`VoiceEngine`]:
//! - [`ParakeetStt`]: NVIDIA Parakeet TDT 0.6B v3 (INT8 ONNX) on the CPU, through an ONNX Runtime
//!   library loaded at run time from the voice directory. Fully offline; no GPU memory.
//! - [`LocalHttpStt`]: an OpenAI-compatible server on this machine
//!   (`POST <base_url>/v1/audio/transcriptions`), loopback only.
//!
//! [`VoiceWorker`] runs either on one dedicated thread, so the UI never waits for a model load or
//! an inference.

mod http;
mod parakeet;
mod worker;

use std::path::{Path, PathBuf};

pub use http::{
    DEFAULT_STT_TIMEOUT, LocalHttpStt, LocalHttpSttConfig, MAX_STT_RESPONSE_BYTES,
    TRANSCRIPTIONS_PATH, encode_wav_pcm16, validate_stt_endpoint,
};
pub use parakeet::{INTRA_OP_THREADS, ParakeetStt, decode_tokens, init_runtime, parse_vocab};
pub use worker::{Transcription, TranscriptionTicket, VoiceWorker};

use crate::{VoiceResult, layout::VoiceLayout};

/// A speech-to-text engine over 16 kHz mono `f32` samples in `[-1, 1]`.
pub trait VoiceEngine: Send {
    /// A short name for logs and settings (`parakeet`, `http`).
    fn name(&self) -> &str;
    /// Transcribes one utterance. The text is raw: run it through [`crate::tidy`] for display.
    fn transcribe(&mut self, pcm_16k: &[f32]) -> VoiceResult<String>;
}

/// Environment variable naming a voice directory to use first.
pub const VOICE_DIR_ENV: &str = "LINES_VOICE_DIR";
/// The application folder of the shared user-local voice directory that may already hold a
/// Parakeet install on this machine. Only read, never written.
const SHARED_VOICE_APP_DIR: &str = "centerpiece";

/// Finds a complete voice directory (Parakeet files and the ONNX Runtime library), in order:
///
/// 1. `LINES_VOICE_DIR`, when set and non-empty;
/// 2. `<lines_data_dir>/voice`, where [`crate::install`] puts the pack;
/// 3. a shared user-local voice directory already installed on this machine, read-only:
///    `%LOCALAPPDATA%\centerpiece\voice` (Windows),
///    `~/Library/Application Support/centerpiece/voice` (macOS),
///    `$XDG_DATA_HOME/centerpiece/voice` or `~/.local/share/centerpiece/voice` (Linux).
///
/// A candidate missing any file is skipped. The two installed locations (2 and 3) must also hold
/// a `manifest.json` written by a finished install, and every file must have its pinned length,
/// so a half-finished install or a different runtime build is never loaded. The variable is the
/// user's explicit choice and only needs every file. Nothing is created or written.
#[must_use]
pub fn discover_voice_dir(lines_data_dir: Option<&Path>) -> Option<PathBuf> {
    discover_in(
        std::env::var_os(VOICE_DIR_ENV).map(PathBuf::from),
        lines_data_dir,
        shared_voice_dir(),
        crate::install::VoicePins::official().as_ref(),
    )
}

fn discover_in(
    from_env: Option<PathBuf>,
    lines_data_dir: Option<&Path>,
    shared: Option<PathBuf>,
    pins: Option<&crate::install::VoicePins>,
) -> Option<PathBuf> {
    if let Some(dir) = from_env.filter(|dir| !dir.as_os_str().is_empty())
        && VoiceLayout::new(&dir).is_complete()
    {
        return Some(dir);
    }
    [lines_data_dir.map(|dir| dir.join("voice")), shared]
        .into_iter()
        .flatten()
        .find(|dir| {
            let layout = VoiceLayout::new(dir);
            layout.is_complete()
                && std::fs::symlink_metadata(layout.manifest()).is_ok_and(|m| m.is_file())
                && pins.is_none_or(|pins| crate::install::has_pinned_sizes(&layout, pins))
        })
}

/// The shared user-local voice directory for this OS, if its root is known.
fn shared_voice_dir() -> Option<PathBuf> {
    let non_empty = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let data_root = if cfg!(windows) {
        non_empty("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        non_empty("HOME").map(|home| home.join("Library").join("Application Support"))
    } else {
        non_empty("XDG_DATA_HOME")
            .filter(|dir| dir.is_absolute())
            .or_else(|| non_empty("HOME").map(|home| home.join(".local").join("share")))
    };
    data_root.map(|root| root.join(SHARED_VOICE_APP_DIR).join("voice"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::STT_FILES;

    fn complete(dir: &Path) {
        let layout = VoiceLayout::new(dir);
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(layout.manifest(), b"{}").expect("manifest");
        std::fs::create_dir_all(layout.stt_dir()).expect("mkdir");
        for name in STT_FILES {
            std::fs::write(layout.stt_dir().join(name), b"x").expect("write");
        }
        std::fs::create_dir_all(layout.ort_dylib().parent().expect("lib")).expect("mkdir");
        std::fs::write(layout.ort_dylib(), b"x").expect("write");
    }

    #[test]
    fn discovery_prefers_the_variable_then_the_data_dir_then_the_shared_dir() {
        let root = tempfile::tempdir().expect("dir");
        let env_dir = root.path().join("env");
        let data_dir = root.path().join("data");
        let shared = root.path().join("shared");
        assert_eq!(discover_in(None, None, None, None), None);
        assert_eq!(
            discover_in(
                Some(env_dir.clone()),
                Some(&data_dir),
                Some(shared.clone()),
                None
            ),
            None,
            "nothing is complete"
        );
        complete(&shared);
        assert_eq!(
            discover_in(
                Some(env_dir.clone()),
                Some(&data_dir),
                Some(shared.clone()),
                None
            ),
            Some(shared.clone())
        );
        complete(&data_dir.join("voice"));
        assert_eq!(
            discover_in(
                Some(env_dir.clone()),
                Some(&data_dir),
                Some(shared.clone()),
                None
            ),
            Some(data_dir.join("voice"))
        );
        complete(&env_dir);
        assert_eq!(
            discover_in(
                Some(env_dir.clone()),
                Some(&data_dir),
                Some(shared.clone()),
                None
            ),
            Some(env_dir)
        );
        assert_eq!(
            discover_in(Some(PathBuf::new()), Some(&data_dir), Some(shared), None),
            Some(data_dir.join("voice")),
            "an empty variable is ignored"
        );
    }

    #[test]
    fn installed_locations_need_a_manifest_and_the_pinned_lengths() {
        let root = tempfile::tempdir().expect("dir");
        let data_dir = root.path().join("data");
        let voice = data_dir.join("voice");
        complete(&voice);
        let pins = |size: u64| crate::install::VoicePins {
            runtime: crate::install::PinnedRuntime {
                archive: crate::install::PinnedFile {
                    url: String::new(),
                    size: 0,
                    sha256: [0; 32],
                    dest: String::new(),
                },
                member: String::new(),
                member_size: size,
                member_sha256: [0; 32],
            },
            stt: STT_FILES
                .iter()
                .map(|name| crate::install::PinnedFile {
                    url: String::new(),
                    size,
                    sha256: [0; 32],
                    dest: format!("stt/{name}"),
                })
                .collect(),
        };
        assert_eq!(
            discover_in(None, Some(&data_dir), None, Some(&pins(1))),
            Some(voice.clone())
        );
        assert_eq!(
            discover_in(None, Some(&data_dir), None, Some(&pins(2))),
            None,
            "wrong lengths"
        );
        // The variable is trusted with any lengths.
        assert_eq!(
            discover_in(Some(voice.clone()), None, None, Some(&pins(2))),
            Some(voice.clone())
        );
        std::fs::remove_file(VoiceLayout::new(&voice).manifest()).expect("rm");
        assert_eq!(
            discover_in(None, Some(&data_dir), None, None),
            None,
            "no manifest: an unfinished install"
        );
    }

    #[test]
    fn the_shared_dir_ends_in_the_app_voice_folder() {
        if let Some(dir) = shared_voice_dir() {
            assert!(dir.ends_with(Path::new(SHARED_VOICE_APP_DIR).join("voice")));
        }
    }
}
