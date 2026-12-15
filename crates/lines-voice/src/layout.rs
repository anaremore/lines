//! Where the voice pack lives inside one voice directory. The installer writes exactly these
//! paths; the engines only read them.
//!
//! ```text
//! <voice_dir>/lib/<onnxruntime.dll | libonnxruntime.dylib | libonnxruntime.so>
//! <voice_dir>/stt/{nemo128.onnx, encoder-model.int8.onnx, decoder_joint-model.int8.onnx,
//!                  vocab.txt, config.json}
//! <voice_dir>/manifest.json
//! <voice_dir>/.staging/*.part   (only while an install runs)
//! ```

use std::path::{Path, PathBuf};

/// Files of the Parakeet TDT 0.6B v3 pack, in `<voice_dir>/stt/`.
pub const STT_FILES: [&str; 5] = [
    "nemo128.onnx",
    "encoder-model.int8.onnx",
    "decoder_joint-model.int8.onnx",
    "vocab.txt",
    "config.json",
];

/// The file name of the ONNX Runtime shared library on this operating system.
#[must_use]
pub const fn ort_dylib_name() -> &'static str {
    if cfg!(windows) {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    }
}

/// Paths inside one voice directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceLayout {
    root: PathBuf,
}

impl VoiceLayout {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<voice_dir>/lib/<ort_dylib_name>`.
    #[must_use]
    pub fn ort_dylib(&self) -> PathBuf {
        self.root.join("lib").join(ort_dylib_name())
    }

    /// `<voice_dir>/stt`.
    #[must_use]
    pub fn stt_dir(&self) -> PathBuf {
        self.root.join("stt")
    }

    /// Every Parakeet file, in [`STT_FILES`] order.
    #[must_use]
    pub fn stt_files(&self) -> [PathBuf; 5] {
        let dir = self.stt_dir();
        STT_FILES.map(|name| dir.join(name))
    }

    /// Whether every Parakeet file is a regular, non-empty file (not a link). Lengths and digests
    /// are the installer's job.
    #[must_use]
    pub fn has_stt(&self) -> bool {
        self.stt_files()
            .iter()
            .all(|path| is_regular_nonempty(path))
    }

    /// Whether the ONNX Runtime library is a regular, non-empty file.
    #[must_use]
    pub fn has_runtime(&self) -> bool {
        is_regular_nonempty(&self.ort_dylib())
    }

    /// Whether this directory holds everything [`crate::ParakeetStt`] needs.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.has_stt() && self.has_runtime()
    }

    /// `<voice_dir>/manifest.json`, written last by the installer.
    #[must_use]
    pub fn manifest(&self) -> PathBuf {
        self.root.join("manifest.json")
    }

    /// `<voice_dir>/.staging`, where downloads stream before they are verified and renamed.
    #[must_use]
    pub fn staging(&self) -> PathBuf {
        self.root.join(".staging")
    }
}

fn is_regular_nonempty(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file() && meta.len() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pack_counts_only_when_every_file_is_there_and_not_empty() {
        let dir = tempfile::tempdir().expect("dir");
        let layout = VoiceLayout::new(dir.path());
        assert!(!layout.is_complete());
        std::fs::create_dir_all(layout.stt_dir()).expect("mkdir");
        let files = layout.stt_files();
        for file in &files[..4] {
            std::fs::write(file, b"x").expect("write");
        }
        assert!(!layout.has_stt());
        // An empty file is a failed download, not a model.
        std::fs::write(&files[4], b"").expect("write");
        assert!(!layout.has_stt());
        std::fs::write(&files[4], b"{}").expect("write");
        assert!(layout.has_stt());
        assert!(!layout.is_complete(), "no runtime yet");
        std::fs::create_dir_all(layout.ort_dylib().parent().expect("lib")).expect("mkdir");
        std::fs::write(layout.ort_dylib(), b"x").expect("write");
        assert!(layout.is_complete());
        assert!(layout.staging().starts_with(dir.path()));
    }
}
