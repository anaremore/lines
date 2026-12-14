//! The Databento API key: the user's own (decision 0033), read when a command needs it, never
//! logged, printed, recorded or committed.
//!
//! Source order:
//! 1. `DATABENTO_API_KEY` (Databento's own convention): an override for this run.
//! 2. The OS keychain, entry [`CREDENTIAL`] (`lines-databento`; the key is its password,
//!    account `databento`, as Settings › Connections saves it): the Windows Credential
//!    Manager (a generic credential), the macOS Keychain (a generic password, service
//!    `lines-databento`), or the Secret Service on Linux (attributes `service` =
//!    `lines-databento`, `username` = `databento`, through `secret-tool`). This reader looks
//!    up by service alone, so an item under another account is read too, but Settings
//!    replaces only the `databento` one.
//! 3. The file named by `LINES_DATABENTO_KEY_FILE` (the key alone, surrounding whitespace
//!    ignored; keep it outside any repository).
//!
//! With none, the source is "not set up" and makes no requests.

use anyhow::{Result, bail};

pub const CREDENTIAL: &str = "lines-databento";
pub const ENV: &str = "DATABENTO_API_KEY";
pub const FILE_ENV: &str = "LINES_DATABENTO_KEY_FILE";

/// The key. `Debug` and `Display` never show it.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: String) -> Result<Self> {
        let key = key.trim().to_string();
        // Databento keys are 32 printable ASCII characters starting with "db-".
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_graphic()) {
            bail!("the Databento API key is empty or has non-printable characters");
        }
        Ok(ApiKey(key))
    }

    pub(crate) fn secret(&self) -> &str {
        &self.0
    }

    /// The environment first (an override), then the OS keychain, then a key file. The
    /// keychain read starts a process on macOS and Linux: call this off the UI thread (the
    /// app uses [`status`], looked up once at startup).
    pub fn load() -> Result<Self> {
        Self::load_from(
            std::env::var(ENV).ok(),
            || keychain::read(CREDENTIAL),
            std::env::var(FILE_ENV).ok(),
        )
    }

    /// [`ApiKey::load`] with its sources given: `env`, then `keychain`, then the key file
    /// `file` names.
    pub fn load_from(
        env: Option<String>,
        keychain: impl FnOnce() -> Result<Option<String>>,
        file: Option<String>,
    ) -> Result<Self> {
        if let Some(k) = env.filter(|k| !k.trim().is_empty()) {
            return ApiKey::new(k);
        }
        match keychain() {
            Ok(Some(k)) if !k.trim().is_empty() => return ApiKey::new(k),
            Ok(_) => {}
            // Never the key: the store and its error only.
            Err(e) => tracing::warn!("{} {CREDENTIAL:?}: {e}", keychain::NAME),
        }
        if let Some(path) = file.filter(|p| !p.trim().is_empty()) {
            return ApiKey::from_file(std::path::Path::new(path.trim()));
        }
        bail!(
            "not set up: no Databento API key (add it to the {} as {CREDENTIAL:?}, set {ENV}, \
             or name a key file in {FILE_ENV})",
            keychain::NAME
        )
    }

    /// The key alone in a file (surrounding whitespace ignored). Errors name the file, never
    /// its content.
    pub fn from_file(path: &std::path::Path) -> Result<Self> {
        let k = std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!(
                "reading the key file {} (named by {FILE_ENV}): {e}",
                path.display()
            )
        })?;
        ApiKey::new(k)
    }

    /// Safe to print: the shape only.
    pub fn describe(&self) -> String {
        format!(
            "{} characters, starts with \"db-\": {}",
            self.0.len(),
            self.0.starts_with("db-")
        )
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// Databento keys are this many characters.
pub const LEN: usize = 32;

/// Whether `key` (surrounding whitespace ignored) has a Databento key's shape: [`LEN`]
/// printable ASCII characters. `Err` says what is wrong in words for Settings, never the key.
pub fn check_format(key: &str) -> std::result::Result<(), String> {
    let key = key.trim();
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err("a Databento API key has only printable ASCII characters (no spaces)".into());
    }
    let n = key.chars().count();
    if n != LEN {
        return Err(format!(
            "a Databento API key is {LEN} characters; this one has {n}"
        ));
    }
    Ok(())
}

/// Whether a usable key exists (`Err`: why not, never the key), looked up once per process
/// unless [`refresh`]ed: the first call reads the environment, the keychain and the key file
/// (the keychain may start a process, at most 5 s); every later call is a cached answer, cheap
/// enough for the UI.
pub fn status() -> std::result::Result<(), String> {
    if let Some(s) = status_if_known() {
        return s;
    }
    let s = lookup();
    let mut slot = STATUS.write().unwrap_or_else(|e| e.into_inner());
    // A refresh that landed meanwhile is newer: keep it.
    slot.get_or_insert(s).clone()
}

/// Look the key up again (Settings › Connections saved a replacement) and cache the answer
/// when it is usable: a lookup that fails (a keychain prompt or timeout) never turns a run's
/// usable key into "not set up" while its feeds run. Reads the keychain: call it off the UI
/// thread.
pub fn refresh() -> std::result::Result<(), String> {
    let s = lookup();
    if s.is_ok() {
        *STATUS.write().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
    }
    s
}

/// [`status`] if it was looked up already (`None`: not yet; nothing is read).
pub fn status_if_known() -> Option<std::result::Result<(), String>> {
    STATUS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn lookup() -> std::result::Result<(), String> {
    let key = ApiKey::load().map_err(|e| format!("{e:#}"))?;
    check_format(key.secret())
}

static STATUS: std::sync::RwLock<Option<std::result::Result<(), String>>> =
    std::sync::RwLock::new(None);

/// The OS keychain's entry `target`: its password, `Ok(None)` when there is none.
mod keychain {
    use anyhow::Result;

    /// A keychain tool that hasn't answered in this long is given up (a locked keychain whose
    /// prompt can't show): no key, said in the log.
    #[cfg(not(windows))]
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// Run `cmd` with no stdin, waiting at most [`TIMEOUT`]: (exit code, stdout). For small
    /// outputs only (a key): stdout is read after the tool exits, so one that filled the pipe
    /// would wait out the timeout.
    #[cfg(not(windows))]
    fn run(mut cmd: std::process::Command) -> std::io::Result<(Option<i32>, Vec<u8>)> {
        use std::io::Read;
        let mut child = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                let mut out = Vec::new();
                if let Some(mut o) = child.stdout.take() {
                    o.read_to_end(&mut out)?;
                }
                return Ok((status.code(), out));
            }
            if start.elapsed() >= TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the keychain didn't answer in 5 s",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    pub const NAME: &str = "Windows Credential Manager";
    #[cfg(target_os = "macos")]
    pub const NAME: &str = "macOS Keychain";
    #[cfg(not(any(windows, target_os = "macos")))]
    pub const NAME: &str = "Secret Service keyring";

    #[cfg(windows)]
    pub fn read(target: &str) -> Result<Option<String>> {
        super::windows::read_generic_password(target)
    }

    /// `security find-generic-password -s <target> -w`: the password alone on stdout. Exit 44
    /// is "not found".
    #[cfg(target_os = "macos")]
    pub fn read(target: &str) -> Result<Option<String>> {
        let mut cmd = std::process::Command::new("/usr/bin/security");
        cmd.args(["find-generic-password", "-s", target, "-w"]);
        let (code, out) = run(cmd)?;
        match code {
            Some(0) => Ok(Some(String::from_utf8(out)?)),
            Some(44) => Ok(None),
            code => anyhow::bail!("security exited with {code:?}"),
        }
    }

    /// `secret-tool lookup service <target>` (libsecret). Not installed, or nothing stored:
    /// no key.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn read(target: &str) -> Result<Option<String>> {
        let mut cmd = std::process::Command::new("secret-tool");
        cmd.args(["lookup", "service", target]);
        let (code, out) = match run(cmd) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if code != Some(0) || out.is_empty() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8(out)?))
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };

    /// The password of a generic credential; `Ok(None)` if there is none.
    pub fn read_generic_password(target: &str) -> Result<Option<String>> {
        let name: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 that outlives the call; on success `cred`
        // points to a system allocation freed below with CredFree.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 {
            // SAFETY: no preconditions.
            let err = unsafe { GetLastError() };
            if err == ERROR_NOT_FOUND {
                return Ok(None);
            }
            bail!("CredReadW failed (error {err})");
        }
        // SAFETY: CredReadW succeeded: the blob pointer and size are valid until CredFree.
        let blob = unsafe {
            let c = &*cred;
            if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            }
        };
        // SAFETY: freed exactly once.
        unsafe { CredFree(cred as *const _) };
        Ok(Some(decode_blob(&blob).unwrap_or_default()))
    }

    /// `cmdkey` stores UTF-16LE; other tools store UTF-8.
    fn decode_blob(blob: &[u8]) -> Option<String> {
        if blob.len() >= 2
            && blob.len().is_multiple_of(2)
            && blob.iter().skip(1).step_by(2).all(|&b| b == 0)
        {
            let units: Vec<u16> = blob
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            return String::from_utf16(&units).ok();
        }
        String::from_utf8(blob.to_vec()).ok()
    }

    #[cfg(test)]
    #[test]
    fn blob_encodings() {
        assert_eq!(decode_blob(b"d\0b\0").as_deref(), Some("db"));
        assert_eq!(decode_blob(b"db").as_deref(), Some("db"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keys_shape_is_checked_and_never_echoed() {
        let mk = |body: &str| format!("{}-{body}", "db");
        assert!(check_format(&mk("ABCDEFGHIJKLMNOPQRSTUVWXYZ01")).is_err());
        let e = check_format(&mk("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123x")).unwrap_err();
        assert!(e.contains("this one has 34"), "{e}");
        assert!(!e.contains("ABCDEF"));
        assert!(check_format(&format!("  {} \n", mk("ABCDEFGHIJKLMNOPQRSTUVWXYZ012"))).is_ok());
        assert!(check_format(&mk("ABCDEFGHIJKLMNOP RSTUVWXYZ012")).is_err());
        assert!(check_format(&mk("ABCDEFGHIJKLMNOPQRSTUVWXYZ012é")).is_err());
    }

    #[test]
    fn the_key_never_shows() {
        let k = ApiKey::new("db-SECRETSECRETSECRETSECRETSECRE".into()).unwrap();
        assert!(!format!("{k:?}").contains("SECRET"));
        assert!(!k.describe().contains("SECRET"));
        assert!(ApiKey::new("  ".into()).is_err());
        assert!(ApiKey::new("db-abc\u{7}".into()).is_err());
    }

    /// The environment overrides the keychain, which comes before the key file; an empty
    /// value is no key; a keychain error falls through; with none, "not set up".
    #[test]
    fn the_key_sources_in_order() {
        const ENV_KEY: &str = "db-ENVENVENVENVENVENVENVENVENVENV";
        const CHAIN_KEY: &str = "db-CHAINCHAINCHAINCHAINCHAINCHAI";
        let chain = || Ok(Some(CHAIN_KEY.to_owned()));
        let k = ApiKey::load_from(Some(ENV_KEY.into()), chain, None).unwrap();
        assert_eq!(k.secret(), ENV_KEY, "the environment overrides");
        let k = ApiKey::load_from(Some("  ".into()), chain, None).unwrap();
        assert_eq!(k.secret(), CHAIN_KEY, "an empty variable is no key");
        let dir = lines_core::scratch::Scratch::new("databento-order");
        let p = dir.join("key.txt");
        std::fs::write(&p, "db-FILEKEYFILEKEYFILEKEYFILEKEYF").unwrap();
        let file = Some(p.display().to_string());
        let k = ApiKey::load_from(None, chain, file.clone()).unwrap();
        assert_eq!(k.secret(), CHAIN_KEY, "the keychain before the file");
        let k = ApiKey::load_from(None, || anyhow::bail!("locked"), file.clone()).unwrap();
        assert_eq!(
            k.secret(),
            "db-FILEKEYFILEKEYFILEKEYFILEKEYF",
            "a keychain error falls through"
        );
        let e = ApiKey::load_from(None, || Ok(None), None).unwrap_err();
        assert!(format!("{e:#}").starts_with("not set up"), "{e:#}");
    }

    #[test]
    fn a_key_file_is_read_trimmed_and_errors_never_show_it() {
        let dir = lines_core::scratch::Scratch::new("databento-key");
        let p = dir.join("key.txt");
        std::fs::write(&p, "  db-FILEKEYFILEKEYFILEKEYFILEKEYF\r\n").unwrap();
        let k = ApiKey::from_file(&p).unwrap();
        assert_eq!(k.secret(), "db-FILEKEYFILEKEYFILEKEYFILEKEYF");
        let missing = ApiKey::from_file(&dir.join("none.txt")).unwrap_err();
        assert!(format!("{missing:#}").contains("none.txt"));
        std::fs::write(&p, "\n").unwrap();
        assert!(ApiKey::from_file(&p).is_err(), "an empty file is no key");
    }
}
