//! The opt-in installer for the Parakeet voice pack.
//!
//! Nothing here runs unless the user asks for it: never at start-up, during discovery or while
//! transcribing. Every artifact is compiled in ([`VoicePins::official`]) with its HTTPS URL, exact
//! byte length and SHA-256 digest:
//!
//! - ONNX Runtime 1.22.0: Microsoft's `Microsoft.ML.OnnxRuntime` NuGet package (one archive for all
//!   platforms), from which only this platform's shared library is extracted, under its own byte
//!   cap, and checked against its own digest;
//! - Parakeet TDT 0.6B v3 (INT8 ONNX, `istupakov/parakeet-tdt-0.6b-v3-onnx`) from Hugging Face at an
//!   immutable commit.
//!
//! Downloads are HTTPS only, with no proxy, and every hop (redirects included) must be on
//! [`PINNED_HOSTS`] or a subdomain in [`PINNED_HOST_SUFFIXES`]. Each file streams into
//! `<voice_dir>/.staging/<name>.part` (`0600` on Unix), aborting the moment it passes its pinned
//! length, and its SHA-256 is compared in constant time before anything is renamed into place.
//! Failure or cancellation removes every `.part` file; `manifest.json` is written last.

use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

use crate::layout::{VoiceLayout, ort_dylib_name};

/// The pinned ONNX Runtime release.
pub const ONNXRUNTIME_VERSION: &str = "1.22.0";
/// Version of `<voice_dir>/manifest.json`.
pub const MANIFEST_VERSION: u32 = 1;
/// Redirects followed per download, at most.
pub const MAX_REDIRECTS: usize = 5;
/// Hosts a download may use (exact names).
pub const PINNED_HOSTS: &[&str] = &["api.nuget.org", "huggingface.co", "hf.co"];
/// Subdomains of these are allowed too (`cas-bridge.xethub.hf.co`, `cdn-lfs.huggingface.co`).
pub const PINNED_HOST_SUFFIXES: &[&str] = &[".hf.co", ".huggingface.co"];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A download that sends nothing for this long fails.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Bytes read per step; cancellation is checked between steps.
const CHUNK_BYTES: usize = 256 * 1024;

/// One file to download, with its pinned length and SHA-256. `dest` is relative to the voice
/// directory (`stt/vocab.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFile {
    pub url: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub dest: String,
}

/// The ONNX Runtime archive and the one member extracted from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRuntime {
    pub archive: PinnedFile,
    /// The library's path inside the archive.
    pub member: String,
    pub member_size: u64,
    pub member_sha256: [u8; 32],
}

/// Everything the installer downloads on this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoicePins {
    pub runtime: PinnedRuntime,
    pub stt: Vec<PinnedFile>,
}

const fn nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("a pinned digest must be lower-case hex"),
    }
}

/// A 64-character hex digest, checked at compile time.
const fn hex32(hex: &str) -> [u8; 32] {
    let bytes = hex.as_bytes();
    assert!(bytes.len() == 64, "a pinned digest has 64 hex characters");
    let mut out = [0_u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nibble(bytes[2 * i]) << 4) | nibble(bytes[2 * i + 1]);
        i += 1;
    }
    out
}

/// `Microsoft.ML.OnnxRuntime` 1.22.0 from NuGet: length and SHA-256 of the package.
const ORT_NUPKG_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.22.0/microsoft.ml.onnxruntime.1.22.0.nupkg";
const ORT_NUPKG_SIZE: u64 = 121_402_697;
const ORT_NUPKG_SHA256: [u8; 32] =
    hex32("d571e63a2329baacb713f441e65ad75284de354db6e1ac435fe4bebbb417986a");

/// This platform's library in the package: `(member, length, SHA-256)`.
const fn ort_member() -> Option<(&'static str, u64, [u8; 32])> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some((
            "runtimes/win-x64/native/onnxruntime.dll",
            12_418_080,
            hex32("579b636403983254346a5c1d80bd28f1519cd1e284cd204f8d4ff41f8d711559"),
        ))
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        Some((
            "runtimes/win-arm64/native/onnxruntime.dll",
            12_679_728,
            hex32("79281671a386ed1baab9dbdbb09fe55f99577011472e9526cf9d0b468bb6bcc7"),
        ))
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some((
            "runtimes/osx-arm64/native/libonnxruntime.dylib",
            33_514_304,
            hex32("6c2f8af5def6e533f17383a4f07dc4eabbd4807d242a478b69f62fcfbe3c1dd3"),
        ))
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some((
            "runtimes/osx-x64/native/libonnxruntime.dylib",
            37_737_280,
            hex32("c3b6c4eb78c7f4b52fb51bfff605176a01cee050f829326bb073ddd22fb42849"),
        ))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some((
            "runtimes/linux-x64/native/libonnxruntime.so",
            21_042_416,
            hex32("3da6146e14e7b8aaec625dde11d6114c7457c87a5f93d744897da8781e35c673"),
        ))
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some((
            "runtimes/linux-arm64/native/libonnxruntime.so",
            17_643_256,
            hex32("0afd69a0ae38c5099fd0e8604dda398ac43dee67cd9c6394b5142b19e82528de"),
        ))
    } else {
        None
    }
}

/// `istupakov/parakeet-tdt-0.6b-v3-onnx` at an immutable commit.
const PARAKEET_BASE: &str = "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/8f23f0c03c8761650bdb5b40aaf3e40d2c15f1ce";
/// `(file, length, SHA-256)`: the graphs' Git LFS object ids and sizes; `vocab.txt` and
/// `config.json` measured.
const PARAKEET_FILES: [(&str, u64, [u8; 32]); 5] = [
    (
        "nemo128.onnx",
        139_764,
        hex32("a9fde1486ebfcc08f328d75ad4610c67835fea58c73ba57e3209a6f6cf019e9f"),
    ),
    (
        "encoder-model.int8.onnx",
        652_183_999,
        hex32("6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09"),
    ),
    (
        "decoder_joint-model.int8.onnx",
        18_202_004,
        hex32("eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70"),
    ),
    (
        "vocab.txt",
        93_939,
        hex32("d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d"),
    ),
    (
        "config.json",
        97,
        hex32("666903c76b9798caf2c210afd4f6cd60b08a8dbf9800ec8d7a3bc0d2148ac466"),
    ),
];

impl VoicePins {
    /// The compiled-in pins, or `None` on a platform without a pinned ONNX Runtime.
    #[must_use]
    pub fn official() -> Option<Self> {
        let (member, member_size, member_sha256) = ort_member()?;
        Some(Self {
            runtime: PinnedRuntime {
                archive: PinnedFile {
                    url: ORT_NUPKG_URL.to_owned(),
                    size: ORT_NUPKG_SIZE,
                    sha256: ORT_NUPKG_SHA256,
                    dest: "onnxruntime.nupkg".to_owned(),
                },
                member: member.to_owned(),
                member_size,
                member_sha256,
            },
            stt: PARAKEET_FILES
                .iter()
                .map(|(name, size, sha256)| PinnedFile {
                    url: format!("{PARAKEET_BASE}/{name}"),
                    size: *size,
                    sha256: *sha256,
                    dest: format!("stt/{name}"),
                })
                .collect(),
        })
    }

    /// Bytes an install downloads.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.runtime.archive.size + self.stt.iter().map(|f| f.size).sum::<u64>()
    }
}

/// Why an install failed. Messages never hold a URL with a query, a local path or file contents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    #[error("there is no pinned voice pack for this platform")]
    Unsupported,
    #[error("download failed: {0}")]
    Download(String),
    #[error("refused: {0}")]
    HostRefused(&'static str),
    #[error("{0} does not have its pinned length")]
    SizeMismatch(String),
    #[error("{0} does not match its pinned SHA-256")]
    DigestMismatch(String),
    #[error("cannot extract the ONNX Runtime library: {0}")]
    Extract(&'static str),
    #[error("the install was cancelled")]
    Cancelled,
    #[error("another install into this folder is running")]
    Busy,
    #[error("disk: {0}")]
    Disk(String),
    #[error("{0} is not a plain path inside the voice folder")]
    UnsafeDestination(String),
}

impl InstallError {
    fn disk(err: &std::io::Error) -> Self {
        Self::Disk(err.kind().to_string())
    }
}

/// Whether a download (or a redirect) may go to `url`: `https` on port 443, no user info, a pinned
/// host name. IP literals, `localhost` and every other name are refused before any connection.
pub fn check_download_url(url: &Url) -> Result<(), InstallError> {
    let refuse = |why| Err(InstallError::HostRefused(why));
    if url.scheme() != "https" {
        return refuse("only https downloads are allowed");
    }
    if url.port_or_known_default() != Some(443) {
        return refuse("only port 443 is allowed");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return refuse("user info is not allowed");
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return refuse("only pinned host names are allowed");
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let pinned = PINNED_HOSTS.contains(&host.as_str())
        || PINNED_HOST_SUFFIXES.iter().any(|suffix| {
            host.strip_suffix(suffix)
                .is_some_and(|label| !label.is_empty() && !label.ends_with('.'))
        });
    if pinned {
        Ok(())
    } else {
        refuse("the host is not a pinned voice download host")
    }
}

/// The next hop of a redirect from `current` to `location`, checked.
pub fn redirect_target(current: &Url, location: &str) -> Result<Url, InstallError> {
    let next = current
        .join(location)
        .map_err(|_| InstallError::HostRefused("a redirect is malformed"))?;
    check_download_url(&next)?;
    Ok(next)
}

/// An opened download: its declared length and its body.
pub struct ArtifactStream {
    pub content_length: Option<u64>,
    pub body: Box<dyn Read + Send>,
}

/// Where artifacts come from: the network ([`HttpsArtifactSource`]), or memory in tests.
pub trait ArtifactSource: Send + Sync {
    fn open(&self, url: &str) -> Result<ArtifactStream, InstallError>;
}

/// Downloads over HTTPS from the pinned hosts, following at most [`MAX_REDIRECTS`] redirects and
/// checking each hop.
pub struct HttpsArtifactSource {
    agent: ureq::Agent,
}

impl Default for HttpsArtifactSource {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_per_read(Some(READ_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }
}

impl ArtifactSource for HttpsArtifactSource {
    fn open(&self, url: &str) -> Result<ArtifactStream, InstallError> {
        let mut current = Url::parse(url)
            .map_err(|_| InstallError::Download("a pinned URL is malformed".to_owned()))?;
        check_download_url(&current)?;
        for _ in 0..=MAX_REDIRECTS {
            let response = self
                .agent
                .get(current.as_str())
                .header("Accept-Encoding", "identity")
                .call()
                .map_err(|_| {
                    InstallError::Download("a download could not be started".to_owned())
                })?;
            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or(InstallError::HostRefused("a redirect has no location"))?;
                current = redirect_target(&current, location)?;
                continue;
            }
            if status != 200 {
                return Err(InstallError::Download(format!(
                    "a download answered HTTP {status}"
                )));
            }
            let content_length = response
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok());
            let body = response.into_body().into_reader();
            return Ok(ArtifactStream {
                content_length,
                body: Box::new(body),
            });
        }
        Err(InstallError::HostRefused("too many redirects"))
    }
}

/// Where an install is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    /// The file downloading now (`stt/encoder-model.int8.onnx`).
    pub current_file: Option<String>,
}

/// Creates `path` for writing, failing if it exists; owner-only on Unix.
fn create_part(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn digest_matches(actual: &[u8], expected: &[u8; 32]) -> bool {
    actual.ct_eq(expected.as_slice()).into()
}

/// Streams `reader` into the new file `part`: exactly `size` bytes (one more aborts at once),
/// SHA-256 compared in constant time, `cancel` checked between chunks. `on_bytes` gets each
/// chunk's length. `name` labels errors.
fn copy_verified(
    reader: &mut dyn Read,
    size: u64,
    sha256: &[u8; 32],
    part: &Path,
    name: &str,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), InstallError> {
    let mut file = create_part(part).map_err(|err| InstallError::disk(&err))?;
    let mut hasher = Sha256::new();
    let mut limited = reader.take(size.saturating_add(1));
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    let mut written: u64 = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(InstallError::Cancelled);
        }
        let read = match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(InstallError::Download(format!("{name} was interrupted"))),
        };
        written += read as u64;
        if written > size {
            return Err(InstallError::SizeMismatch(name.to_owned()));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|err| InstallError::disk(&err))?;
        on_bytes(read as u64);
    }
    if written != size {
        return Err(InstallError::SizeMismatch(name.to_owned()));
    }
    if !digest_matches(&hasher.finalize(), sha256) {
        return Err(InstallError::DigestMismatch(name.to_owned()));
    }
    file.sync_all().map_err(|err| InstallError::disk(&err))
}

/// Extracts `runtime.member` from the verified archive into the new file `out`, refused unless the
/// archive declares exactly its pinned length, read under a cap whatever it declares (a zip bomb
/// stops there), and checked against its own digest.
fn extract_member(
    archive: &Path,
    runtime: &PinnedRuntime,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<(), InstallError> {
    let file = File::open(archive).map_err(|err| InstallError::disk(&err))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|_| InstallError::Extract("the archive is not a zip file"))?;
    let mut entry = zip
        .by_name(&runtime.member)
        .map_err(|_| InstallError::Extract("the archive lacks the library"))?;
    if entry.size() != runtime.member_size {
        return Err(InstallError::SizeMismatch(ort_dylib_name().to_owned()));
    }
    copy_verified(
        &mut entry,
        runtime.member_size,
        &runtime.member_sha256,
        out,
        ort_dylib_name(),
        cancel,
        &mut |_| {},
    )
}

/// Removes every staged file it still holds when dropped: on failure, cancellation or panic.
struct Staging {
    dir: PathBuf,
    parts: Vec<PathBuf>,
}

impl Staging {
    fn part_for(&mut self, dest: &str) -> PathBuf {
        let part = self
            .dir
            .join(format!("{}.part", dest.replace(['/', '\\'], "__")));
        // A part left by a crash is never reused.
        let _ = std::fs::remove_file(&part);
        self.parts.push(part.clone());
        part
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        for part in self.parts.drain(..) {
            let _ = std::fs::remove_file(part);
        }
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn manifest_json(pins: &VoicePins) -> serde_json::Value {
    let entry = |path: String, size: u64, sha: &[u8; 32]| serde_json::json!({ "path": path, "size": size, "sha256": hex(sha) });
    let lib = format!("lib/{}", ort_dylib_name());
    let mut files = vec![entry(
        lib,
        pins.runtime.member_size,
        &pins.runtime.member_sha256,
    )];
    files.extend(
        pins.stt
            .iter()
            .map(|f| entry(f.dest.clone(), f.size, &f.sha256)),
    );
    serde_json::json!({
        "version": MANIFEST_VERSION,
        "onnxruntime_version": ONNXRUNTIME_VERSION,
        "files": files,
    })
}

/// `manifest.json` larger than this is not one the installer wrote.
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// `dest` joined to the voice directory, if it is a plain relative path (only normal
/// components: no root, drive prefix, `.` or `..`), so a pin can never write or read outside it.
fn dest_path(root: &Path, dest: &str) -> Option<PathBuf> {
    let relative = Path::new(dest);
    let mut components = relative.components().peekable();
    (components.peek().is_some()
        && components.all(|c| matches!(c, std::path::Component::Normal(_))))
    .then(|| root.join(relative))
}

/// Whether `layout` already holds exactly what `pins` describes: a matching manifest (a regular
/// file of sane size, not a link) and every file at its pinned length. Digests are checked at
/// install time, not here.
#[must_use]
pub fn is_installed(layout: &VoiceLayout, pins: &VoicePins) -> bool {
    let manifest = layout.manifest();
    if !std::fs::symlink_metadata(&manifest)
        .is_ok_and(|m| m.is_file() && m.len() <= MAX_MANIFEST_BYTES)
    {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&manifest) else {
        return false;
    };
    let Ok(found) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    if found != manifest_json(pins) {
        return false;
    }
    has_pinned_sizes(layout, pins)
}

/// Whether the runtime library and every Parakeet file in `layout` have their pinned lengths.
#[must_use]
pub fn has_pinned_sizes(layout: &VoiceLayout, pins: &VoicePins) -> bool {
    let size_ok = |path: &Path, size: u64| {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
    };
    size_ok(&layout.ort_dylib(), pins.runtime.member_size)
        && pins
            .stt
            .iter()
            .all(|f| dest_path(layout.root(), &f.dest).is_some_and(|path| size_ok(&path, f.size)))
}

/// Voice directories with an install running in this process.
static INSTALLING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Holds `dir` in [`INSTALLING`] until dropped.
struct InstallLock(PathBuf);

impl InstallLock {
    fn take(dir: &Path) -> Result<Self, InstallError> {
        let mut running = INSTALLING
            .lock()
            .map_err(|_| InstallError::Disk("install lock poisoned".to_owned()))?;
        if running.iter().any(|d| d == dir) {
            return Err(InstallError::Busy);
        }
        running.push(dir.to_path_buf());
        Ok(Self(dir.to_path_buf()))
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        if let Ok(mut running) = INSTALLING.lock() {
            running.retain(|d| *d != self.0);
        }
    }
}

/// Downloads, verifies and installs the voice pack into `voice_dir`, reporting progress after
/// every chunk. Does nothing if it is already installed. Returns the installed layout.
///
/// Nothing in `voice_dir` changes until every file is downloaded and verified; then the files are
/// renamed into place and `manifest.json` is written last. Setting `cancel` stops it between
/// chunks and removes every staged file.
pub fn install_voice_pack(
    voice_dir: &Path,
    pins: &VoicePins,
    source: &dyn ArtifactSource,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&InstallProgress),
) -> Result<VoiceLayout, InstallError> {
    if let Some(bad) = std::iter::once(&pins.runtime.archive)
        .chain(&pins.stt)
        .find(|file| dest_path(voice_dir, &file.dest).is_none())
    {
        return Err(InstallError::UnsafeDestination(bad.dest.clone()));
    }
    // Keyed on the canonical path, so `C:\Data\voice` and `c:\data\voice` are one folder.
    create_private_dir(voice_dir).map_err(|err| InstallError::disk(&err))?;
    let key = std::fs::canonicalize(voice_dir).unwrap_or_else(|_| voice_dir.to_path_buf());
    let _lock = InstallLock::take(&key)?;
    let layout = VoiceLayout::new(voice_dir);
    if is_installed(&layout, pins) {
        return Ok(layout);
    }
    create_private_dir(layout.root()).map_err(|err| InstallError::disk(&err))?;
    create_private_dir(&layout.staging()).map_err(|err| InstallError::disk(&err))?;
    let mut staging = Staging {
        dir: layout.staging(),
        parts: Vec::new(),
    };
    let mut progress = InstallProgress {
        downloaded_bytes: 0,
        total_bytes: pins.total_bytes(),
        current_file: None,
    };
    on_progress(&progress);
    // (staged file, final path), renamed only once everything is verified.
    let mut ready: Vec<(PathBuf, PathBuf)> = Vec::new();
    let downloads = std::iter::once((&pins.runtime.archive, true))
        .chain(pins.stt.iter().map(|file| (file, false)));
    for (file, is_runtime) in downloads {
        if cancel.load(Ordering::Acquire) {
            return Err(InstallError::Cancelled);
        }
        progress.current_file = Some(file.dest.clone());
        on_progress(&progress);
        let part = staging.part_for(&file.dest);
        let mut stream = source.open(&file.url)?;
        if stream.content_length.is_some_and(|len| len != file.size) {
            return Err(InstallError::SizeMismatch(file.dest.clone()));
        }
        copy_verified(
            &mut stream.body,
            file.size,
            &file.sha256,
            &part,
            &file.dest,
            cancel,
            &mut |n| {
                progress.downloaded_bytes += n;
                on_progress(&progress);
            },
        )?;
        drop(stream);
        if is_runtime {
            let library = staging.part_for(&format!("lib/{}", ort_dylib_name()));
            extract_member(&part, &pins.runtime, &library, cancel)?;
            let _ = std::fs::remove_file(&part);
            ready.push((library, layout.ort_dylib()));
        } else {
            let dest = dest_path(layout.root(), &file.dest)
                .ok_or_else(|| InstallError::UnsafeDestination(file.dest.clone()))?;
            ready.push((part, dest));
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err(InstallError::Cancelled);
    }
    let _ = std::fs::remove_file(layout.manifest());
    for (from, to) in &ready {
        if let Some(parent) = to.parent() {
            create_private_dir(parent).map_err(|err| InstallError::disk(&err))?;
        }
        std::fs::rename(from, to).map_err(|err| InstallError::disk(&err))?;
    }
    let bytes = serde_json::to_vec_pretty(&manifest_json(pins))
        .map_err(|_| InstallError::Disk("cannot write the manifest".to_owned()))?;
    let part = staging.part_for("manifest.json");
    {
        let mut file = create_part(&part).map_err(|err| InstallError::disk(&err))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|err| InstallError::disk(&err))?;
    }
    std::fs::rename(&part, layout.manifest()).map_err(|err| InstallError::disk(&err))?;
    progress.current_file = None;
    on_progress(&progress);
    drop(staging);
    Ok(layout)
}

/// An install running on its own thread.
pub struct InstallHandle {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<Result<VoiceLayout, InstallError>>,
}

impl InstallHandle {
    /// Starts installing the official pins into `voice_dir` on a `lines-voice-install` thread.
    /// Only call this when the user asked for the install.
    pub fn start(
        voice_dir: PathBuf,
        mut on_progress: impl FnMut(&InstallProgress) + Send + 'static,
    ) -> Result<Self, InstallError> {
        let pins = VoicePins::official().ok_or(InstallError::Unsupported)?;
        Self::start_with(
            voice_dir,
            pins,
            Box::new(HttpsArtifactSource::default()),
            move |p| {
                on_progress(p);
            },
        )
    }

    /// Like [`Self::start`], with explicit pins and source.
    pub fn start_with(
        voice_dir: PathBuf,
        pins: VoicePins,
        source: Box<dyn ArtifactSource>,
        mut on_progress: impl FnMut(&InstallProgress) + Send + 'static,
    ) -> Result<Self, InstallError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let join = std::thread::Builder::new()
            .name("lines-voice-install".to_owned())
            .spawn(move || {
                install_voice_pack(&voice_dir, &pins, source.as_ref(), &flag, &mut on_progress)
            })
            .map_err(|err| InstallError::disk(&err))?;
        Ok(Self { cancel, join })
    }

    /// Asks the install to stop; staged files are removed.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Whether the install has ended.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.join.is_finished()
    }

    /// Waits for the outcome.
    pub fn join(self) -> Result<VoiceLayout, InstallError> {
        self.join.join().unwrap_or(Err(InstallError::Disk(
            "the install thread panicked".to_owned(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, io::Cursor, sync::Mutex};

    use super::*;
    use crate::layout::STT_FILES;

    fn sha(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn zip_with(member: &str, data: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file(member, options).expect("start");
        writer.write_all(data).expect("write");
        writer.finish().expect("finish").into_inner()
    }

    /// Serves canned bytes per URL. `gate` blocks a URL's body until released.
    #[derive(Default)]
    struct MemorySource {
        files: HashMap<String, Vec<u8>>,
        declared: HashMap<String, u64>,
        opened: Mutex<Vec<String>>,
    }

    impl ArtifactSource for MemorySource {
        fn open(&self, url: &str) -> Result<ArtifactStream, InstallError> {
            self.opened.lock().expect("lock").push(url.to_owned());
            let data = self
                .files
                .get(url)
                .cloned()
                .ok_or_else(|| InstallError::Download("HTTP 404".to_owned()))?;
            Ok(ArtifactStream {
                content_length: self.declared.get(url).copied().or(Some(data.len() as u64)),
                body: Box::new(Cursor::new(data)),
            })
        }
    }

    /// Small fake pins over a fake archive, and a source serving them.
    fn fixture() -> (VoicePins, MemorySource) {
        let library = b"fake runtime library".to_vec();
        let member = "runtimes/test/native/lib";
        let archive = zip_with(member, &library);
        let mut source = MemorySource::default();
        let archive_url = "https://api.nuget.org/ort.nupkg".to_owned();
        source.files.insert(archive_url.clone(), archive.clone());
        let stt = STT_FILES
            .iter()
            .map(|name| {
                let data = format!("contents of {name}").into_bytes();
                let url = format!("https://huggingface.co/x/{name}");
                source.files.insert(url.clone(), data.clone());
                PinnedFile {
                    url,
                    size: data.len() as u64,
                    sha256: sha(&data),
                    dest: format!("stt/{name}"),
                }
            })
            .collect();
        let pins = VoicePins {
            runtime: PinnedRuntime {
                archive: PinnedFile {
                    url: archive_url,
                    size: archive.len() as u64,
                    sha256: sha(&archive),
                    dest: "onnxruntime.nupkg".to_owned(),
                },
                member: member.to_owned(),
                member_size: library.len() as u64,
                member_sha256: sha(&library),
            },
            stt,
        };
        (pins, source)
    }

    fn run(
        dir: &Path,
        pins: &VoicePins,
        source: &MemorySource,
        cancel: &AtomicBool,
    ) -> (Result<VoiceLayout, InstallError>, Vec<InstallProgress>) {
        let mut seen = Vec::new();
        let result = install_voice_pack(dir, pins, source, cancel, &mut |p| seen.push(p.clone()));
        (result, seen)
    }

    fn no_parts(dir: &Path) -> bool {
        let staging = VoiceLayout::new(dir).staging();
        std::fs::read_dir(&staging).map_or(true, |entries| entries.count() == 0)
    }

    #[test]
    fn the_official_pins_are_https_on_pinned_hosts() {
        let Some(pins) = VoicePins::official() else {
            return;
        };
        let urls = std::iter::once(&pins.runtime.archive).chain(&pins.stt);
        for file in urls {
            check_download_url(&Url::parse(&file.url).expect("url")).expect(&file.url);
            assert!(file.size > 0);
        }
        assert!(
            pins.stt
                .iter()
                .all(|f| f.url.contains("8f23f0c03c8761650bdb5b40aaf3e40d2c15f1ce"))
        );
        assert_eq!(pins.stt.len(), STT_FILES.len());
        assert!(pins.runtime.member.ends_with(ort_dylib_name()));
        assert!(pins.runtime.member_size < pins.runtime.archive.size);
        assert_eq!(
            pins.total_bytes(),
            121_402_697 + 139_764 + 652_183_999 + 18_202_004 + 93_939 + 97
        );
    }

    #[test]
    fn only_https_on_pinned_hosts_is_allowed() {
        for good in [
            "https://api.nuget.org/v3/x",
            "https://huggingface.co/a",
            "https://hf.co/a",
            "https://cas-bridge.xethub.hf.co/a",
            "https://cdn-lfs.huggingface.co/a",
            "https://HuggingFace.co./a",
        ] {
            check_download_url(&Url::parse(good).expect("url")).expect(good);
        }
        for bad in [
            "http://huggingface.co/a",
            "https://huggingface.co:8443/a",
            "https://user@huggingface.co/a",
            "https://evilhuggingface.co/a",
            "https://huggingface.co.evil.example/a",
            "https://.hf.co/a",
            "https://github.com/a",
            "https://127.0.0.1/a",
            "https://[::1]/a",
            "https://localhost/a",
        ] {
            assert!(
                check_download_url(&Url::parse(bad).expect("url")).is_err(),
                "{bad}"
            );
        }
        let from = Url::parse("https://huggingface.co/x/y").expect("url");
        assert_eq!(
            redirect_target(&from, "/x/z").expect("relative").as_str(),
            "https://huggingface.co/x/z"
        );
        redirect_target(&from, "https://cas-bridge.xethub.hf.co/obj").expect("cdn");
        assert!(redirect_target(&from, "https://example.com/obj").is_err());
        assert!(redirect_target(&from, "http://cdn-lfs.huggingface.co/obj").is_err());
    }

    #[test]
    fn a_verified_pack_installs_with_progress_and_a_manifest_last() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, source) = fixture();
        let (result, seen) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        let layout = result.expect("installed");
        assert!(layout.is_complete());
        assert_eq!(
            std::fs::read(layout.ort_dylib()).expect("lib"),
            b"fake runtime library"
        );
        assert!(is_installed(&layout, &pins));
        assert!(no_parts(dir.path()));
        assert!(
            !layout.root().join("onnxruntime.nupkg").exists(),
            "archive removed"
        );
        let last = seen.last().expect("progress");
        assert_eq!(last.downloaded_bytes, pins.total_bytes());
        assert_eq!(last.total_bytes, pins.total_bytes());
        assert!(
            seen.iter()
                .any(|p| p.current_file.as_deref() == Some("stt/vocab.txt"))
        );
        assert!(
            seen.windows(2)
                .all(|w| w[0].downloaded_bytes <= w[1].downloaded_bytes)
        );
        // A second install downloads nothing.
        let opened = source.opened.lock().expect("lock").len();
        run(dir.path(), &pins, &source, &AtomicBool::new(false))
            .0
            .expect("again");
        assert_eq!(source.opened.lock().expect("lock").len(), opened);
    }

    #[test]
    fn a_destination_outside_the_voice_folder_is_refused_before_anything_downloads() {
        for bad in [
            "../evil.dll",
            "stt/../../evil",
            "./stt/x",
            "",
            "/etc/passwd",
            "C:\\Windows\\evil.dll",
            "\\\\server\\share\\x",
        ] {
            // Drive and UNC prefixes are only paths on Windows.
            if bad.contains(['\\', ':']) && !cfg!(windows) {
                continue;
            }
            let dir = tempfile::tempdir().expect("dir");
            let (mut pins, source) = fixture();
            pins.stt[0].dest = bad.to_owned();
            let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
            assert_eq!(
                result.expect_err("refused"),
                InstallError::UnsafeDestination(bad.to_owned()),
                "{bad:?}"
            );
            assert!(source.opened.lock().expect("lock").is_empty(), "{bad:?}");
            assert!(!has_pinned_sizes(&VoiceLayout::new(dir.path()), &pins));
        }
        assert_eq!(
            dest_path(Path::new("v"), "stt/vocab.txt"),
            Some(Path::new("v").join("stt/vocab.txt"))
        );
    }

    #[test]
    fn a_manifest_that_is_not_a_small_regular_file_is_not_an_install() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, source) = fixture();
        let layout = run(dir.path(), &pins, &source, &AtomicBool::new(false))
            .0
            .expect("installed");
        assert!(is_installed(&layout, &pins));
        let text = std::fs::read(layout.manifest()).expect("manifest");
        let mut padded = text.clone();
        padded.resize(usize::try_from(MAX_MANIFEST_BYTES).expect("fits") + 1, b' ');
        std::fs::write(layout.manifest(), &padded).expect("write");
        assert!(!is_installed(&layout, &pins), "oversized manifest");
        std::fs::remove_file(layout.manifest()).expect("rm");
        std::fs::create_dir(layout.manifest()).expect("mkdir");
        assert!(!is_installed(&layout, &pins), "a directory");
        std::fs::remove_dir(layout.manifest()).expect("rmdir");
        std::fs::write(layout.manifest(), &text).expect("write");
        assert!(is_installed(&layout, &pins));
    }

    #[test]
    fn copy_verified_takes_the_largest_size_without_overflow() {
        let dir = tempfile::tempdir().expect("dir");
        let data = b"abc";
        let mut reader: &[u8] = data;
        let result = copy_verified(
            &mut reader,
            u64::MAX,
            &sha(data),
            &dir.path().join("x.part"),
            "x",
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(result, Err(InstallError::SizeMismatch("x".to_owned())));
    }

    #[test]
    fn a_digest_mismatch_is_refused_and_nothing_is_installed() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut pins, source) = fixture();
        pins.stt[3].sha256[0] ^= 0xff;
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert_eq!(
            result.expect_err("mismatch"),
            InstallError::DigestMismatch("stt/vocab.txt".to_owned())
        );
        let layout = VoiceLayout::new(dir.path());
        assert!(
            !layout.has_runtime() && !layout.has_stt(),
            "nothing renamed"
        );
        assert!(!layout.manifest().exists());
        assert!(no_parts(dir.path()));
    }

    #[test]
    fn the_extracted_library_needs_its_own_digest() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut pins, source) = fixture();
        pins.runtime.member_sha256[5] ^= 1;
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert!(matches!(result, Err(InstallError::DigestMismatch(_))));
        pins.runtime.member_sha256[5] ^= 1;
        pins.runtime.member_size += 1;
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert!(matches!(result, Err(InstallError::SizeMismatch(_))));
        pins.runtime.member_size -= 1;
        pins.runtime.member = "runtimes/other/lib".to_owned();
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert!(matches!(result, Err(InstallError::Extract(_))));
        assert!(no_parts(dir.path()));
    }

    #[test]
    fn wrong_lengths_are_refused_early_or_at_the_cap() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, mut source) = fixture();
        // A declared length that differs is refused before anything is read.
        source.declared.insert(pins.stt[0].url.clone(), 999);
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert!(matches!(result, Err(InstallError::SizeMismatch(_))));
        // A body longer than pinned stops at the cap.
        let (pins, mut source) = fixture();
        source.declared.clear();
        let url = pins.stt[1].url.clone();
        let mut longer = source.files[&url].clone();
        longer.extend_from_slice(&[0; 1_000]);
        source.declared.insert(url.clone(), pins.stt[1].size);
        source.files.insert(url, longer);
        let (result, _) = run(dir.path(), &pins, &source, &AtomicBool::new(false));
        assert!(matches!(result, Err(InstallError::SizeMismatch(_))));
        assert!(no_parts(dir.path()));
    }

    #[test]
    fn cancelling_stops_and_cleans_up() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, source) = fixture();
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        let result = install_voice_pack(dir.path(), &pins, &source, &cancel, &mut |p| {
            calls += 1;
            // Cancel in the middle of the Parakeet files.
            if p.current_file.as_deref() == Some("stt/encoder-model.int8.onnx") {
                cancel.store(true, Ordering::Release);
            }
        });
        assert_eq!(result.expect_err("cancelled"), InstallError::Cancelled);
        assert!(calls > 1);
        let layout = VoiceLayout::new(dir.path());
        assert!(!layout.has_runtime() && !layout.manifest().exists());
        assert!(no_parts(dir.path()));
        assert!(!layout.staging().exists(), "the staging folder is removed");
    }

    #[test]
    fn a_missing_download_fails_cleanly_and_the_thread_api_reports_it() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, mut source) = fixture();
        source.files.remove(&pins.stt[4].url);
        let handle =
            InstallHandle::start_with(dir.path().to_path_buf(), pins, Box::new(source), |_| {})
                .expect("start");
        assert!(matches!(handle.join(), Err(InstallError::Download(_))));
        assert!(no_parts(dir.path()));
    }

    #[test]
    fn a_second_install_into_the_same_folder_is_refused_while_one_runs() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, source) = fixture();
        let mut nested = None;
        let result = install_voice_pack(
            dir.path(),
            &pins,
            &source,
            &AtomicBool::new(false),
            &mut |_| {
                if nested.is_none() {
                    let (pins, source) = fixture();
                    nested = Some(run(dir.path(), &pins, &source, &AtomicBool::new(false)).0);
                }
            },
        );
        result.expect("the first install finishes");
        assert_eq!(
            nested.expect("tried").expect_err("busy"),
            InstallError::Busy
        );
    }

    #[test]
    fn a_handle_can_be_cancelled_before_it_downloads() {
        let dir = tempfile::tempdir().expect("dir");
        let (pins, source) = fixture();
        let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let handle = InstallHandle::start_with(
            dir.path().to_path_buf(),
            pins,
            Box::new(source),
            move |p: &InstallProgress| {
                // Hold the first report until the test has cancelled.
                if p.current_file.is_none() && p.downloaded_bytes == 0 {
                    let _ = go_rx.recv();
                }
            },
        )
        .expect("start");
        handle.cancel();
        go_tx.send(()).expect("release");
        assert_eq!(
            handle.join().expect_err("cancelled"),
            InstallError::Cancelled
        );
        assert!(!VoiceLayout::new(dir.path()).has_runtime());
    }
}
