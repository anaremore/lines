//! Local-only OS IPC transport and per-run session token (decision 0040).
//!
//! - **Windows:** Named Pipe (`\\.\pipe\lines-agent-<user-hash>`) created with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE` and an explicit protected DACL (`D:P(A;;GA;;;<user-sid>)`)
//!   granting access only to the current user SID. Peer PID is read via
//!   `GetNamedPipeClientProcessId`.
//! - **Unix (macOS / Linux):** Unix domain socket inside a `0700` directory with `0600` socket
//!   permissions; peer UID is verified against `geteuid()` via `UnixStream::peer_cred()`.
//! - **Session token:** 256-bit random hex string written to `<data_dir>/agent.token` (`0600` on
//!   Unix) and removed on [`TokenFile`] drop.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Identity of a connected local peer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerInfo {
    pub pid: Option<u32>,
}

/// Platform-specific local IPC address (never TCP).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg(windows)]
    NamedPipe(String),
    #[cfg(unix)]
    UnixSocket(PathBuf),
}

impl Endpoint {
    pub fn display(&self) -> String {
        match self {
            #[cfg(windows)]
            Endpoint::NamedPipe(name) => name.clone(),
            #[cfg(unix)]
            Endpoint::UnixSocket(path) => path.display().to_string(),
        }
    }

    pub fn from_override(raw: &str) -> Result<Self> {
        if raw.trim().is_empty() {
            bail!("agent IPC endpoint must not be empty");
        }
        #[cfg(windows)]
        {
            if !raw.starts_with(r"\\.\pipe\") {
                bail!("Windows agent IPC endpoint must start with \\\\.\\pipe\\ (got {raw:?})");
            }
            Ok(Endpoint::NamedPipe(raw.to_owned()))
        }
        #[cfg(unix)]
        {
            Ok(Endpoint::UnixSocket(PathBuf::from(raw)))
        }
    }
}

/// Default local IPC endpoint for the current OS user.
pub fn default_endpoint(data_dir: &Path) -> Result<Endpoint> {
    #[cfg(windows)]
    {
        let _ = data_dir;
        let sid = win::current_user_sid_string()?;
        let hash = fnv1a64(sid.as_bytes());
        Ok(Endpoint::NamedPipe(format!(
            r"\\.\pipe\lines-agent-{hash:016x}"
        )))
    }
    #[cfg(unix)]
    {
        Ok(Endpoint::UnixSocket(
            data_dir.join("agent").join("agent.sock"),
        ))
    }
}

/// Default per-run session token file path under `data_dir`.
pub fn default_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("agent.token")
}

/// Per-run 256-bit random session token stored in an owner-only file and removed on drop.
pub struct TokenFile {
    path: PathBuf,
    token: String,
}

impl TokenFile {
    pub fn create(path: PathBuf) -> Result<Self> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random token: {e}"))?;
        let mut token = String::with_capacity(64);
        for b in raw {
            use std::fmt::Write as _;
            let _ = write!(&mut token, "{b:02x}");
        }
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        let tmp = path.with_extension(format!("token.{}.tmp", std::process::id()));
        write_private_file(&tmp, token.as_bytes())?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("install token file {}", path.display()))?;
        Ok(TokenFile { path, token })
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Read the session token written by the running `lines` instance.
pub fn read_token(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read agent session token {}", path.display()))?;
    let trimmed = text.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("agent session token {} is malformed", path.display());
    }
    Ok(trimmed.to_owned())
}

fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create dir {}", dir.display()))?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).with_context(|| format!("create dir {}", dir.display()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create private file {}", path.display()))?
    };
    #[cfg(not(unix))]
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("create private file {}", path.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

// ---- platform listener & client stream ------------------------------------------------------

#[cfg(windows)]
pub type ServerStream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
pub type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
pub type ServerStream = tokio::net::UnixStream;
#[cfg(unix)]
pub type ClientStream = tokio::net::UnixStream;

/// Local IPC listener bound to [`Endpoint`].
pub struct Listener {
    #[cfg(windows)]
    pipe_name: String,
    #[cfg(windows)]
    next: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(unix)]
    path: PathBuf,
}

impl Listener {
    pub fn bind(endpoint: &Endpoint) -> Result<Self> {
        #[cfg(windows)]
        match endpoint {
            Endpoint::NamedPipe(name) => {
                let first = win::create_pipe(name, true)?;
                Ok(Listener {
                    pipe_name: name.clone(),
                    next: first,
                })
            }
        }
        #[cfg(unix)]
        match endpoint {
            Endpoint::UnixSocket(path) => {
                use std::os::unix::fs::PermissionsExt;
                if let Some(parent) = path.parent() {
                    create_private_dir(parent)?;
                }
                if path.exists() {
                    // Never unlink a socket another live Lines instance is serving.
                    match std::os::unix::net::UnixStream::connect(path) {
                        Ok(_) => bail!(
                            "another Lines agent listener is already active at {}",
                            path.display()
                        ),
                        Err(_) => {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                let inner = tokio::net::UnixListener::bind(path)
                    .with_context(|| format!("bind unix socket {}", path.display()))?;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                    .with_context(|| format!("chmod 0600 {}", path.display()))?;
                Ok(Listener {
                    inner,
                    path: path.clone(),
                })
            }
        }
    }

    pub async fn accept(&mut self) -> Result<(ServerStream, PeerInfo)> {
        #[cfg(windows)]
        {
            self.next.connect().await.context("accept named pipe")?;
            let connected =
                std::mem::replace(&mut self.next, win::create_pipe(&self.pipe_name, false)?);
            let pid = win::peer_pid(&connected);
            Ok((connected, PeerInfo { pid }))
        }
        #[cfg(unix)]
        {
            let (stream, _) = self.inner.accept().await.context("accept unix socket")?;
            let cred = stream.peer_cred().context("read unix peer_cred")?;
            // Safety: geteuid() has no preconditions and returns the effective UID of this process.
            let my_uid = unsafe { libc::geteuid() };
            if cred.uid() != my_uid {
                bail!(
                    "refused connection from uid {} (expected {my_uid})",
                    cred.uid()
                );
            }
            let pid = cred.pid().and_then(|p| u32::try_from(p).ok());
            Ok((stream, PeerInfo { pid }))
        }
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Connect to the running app's local IPC endpoint.
pub async fn connect(endpoint: &Endpoint) -> Result<ClientStream> {
    #[cfg(windows)]
    match endpoint {
        Endpoint::NamedPipe(name) => {
            use tokio::net::windows::named_pipe::ClientOptions;
            // ERROR_PIPE_BUSY (231) can occur briefly while the server cycles instances.
            let mut attempts = 0u32;
            loop {
                match ClientOptions::new().open(name) {
                    Ok(c) => return Ok(c),
                    Err(e) if e.raw_os_error() == Some(231) && attempts < 20 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("open named pipe {name}"));
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    match endpoint {
        Endpoint::UnixSocket(path) => tokio::net::UnixStream::connect(path)
            .await
            .with_context(|| format!("connect unix socket {}", path.display())),
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    use anyhow::{Context, Result, bail};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// RAII guard for a Win32 `HANDLE`.
    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // Safety: handle came from OpenProcessToken and is closed once.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for memory allocated by Win32 (`LocalFree`).
    struct LocalGuard(*mut c_void);
    impl Drop for LocalGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // Safety: pointer was allocated by ConvertSidToStringSidW or
                // ConvertStringSecurityDescriptorToSecurityDescriptorW.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    /// Current Windows user's SID string (e.g. `"S-1-5-21-..."`).
    pub fn current_user_sid_string() -> Result<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // Safety: GetCurrentProcess() returns a pseudo-handle; OpenProcessToken writes `token`.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            bail!("OpenProcessToken failed: os error {}", unsafe {
                GetLastError()
            });
        }
        let _token_guard = HandleGuard(token);

        let mut needed: u32 = 0;
        // Safety: querying required buffer size for TokenUser.
        unsafe {
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            bail!("GetTokenInformation(size) failed: os error {}", unsafe {
                GetLastError()
            });
        }
        let mut buf = vec![0u8; needed as usize];
        // Safety: `buf` is at least `needed` bytes and valid for writes.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            bail!("GetTokenInformation failed: os error {}", unsafe {
                GetLastError()
            });
        }
        // Safety: `TokenUser` populates a `TOKEN_USER` struct at the start of `buf`.
        let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        let mut wide: *mut u16 = std::ptr::null_mut();
        // Safety: `sid` is valid for the lifetime of `buf`; `wide` is freed via `LocalGuard`.
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide) };
        if ok == 0 || wide.is_null() {
            bail!("ConvertSidToStringSidW failed: os error {}", unsafe {
                GetLastError()
            });
        }
        let _wide_guard = LocalGuard(wide.cast::<c_void>());
        let mut len = 0usize;
        // Safety: `ConvertSidToStringSidW` produces a NUL-terminated UTF-16 string.
        while unsafe { *wide.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(wide, len) };
        Ok(String::from_utf16_lossy(slice))
    }

    /// Create a Named Pipe instance restricted by a protected DACL to the current user SID only.
    pub fn create_pipe(name: &str, first: bool) -> Result<NamedPipeServer> {
        let sid = current_user_sid_string()?;
        // Protected DACL (`D:P`) granting Generic All (`GA`) ONLY to the current user SID.
        let sddl = format!("D:P(A;;GA;;;{sid})\0");
        let sddl_wide: Vec<u16> = sddl.encode_utf16().collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // Safety: `sddl_wide` is NUL-terminated; `sd` is freed by `LocalGuard` after pipe creation.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            bail!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: os error {}",
                unsafe { GetLastError() }
            );
        }
        let _sd_guard = LocalGuard(sd);

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first);
        // Safety: `sa` and `sd` remain valid for the duration of the synchronous CreateNamedPipeW call.
        unsafe {
            opts.create_with_security_attributes_raw(
                name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
            )
        }
        .with_context(|| format!("create named pipe {name} (first={first})"))
    }

    /// Connected client's PID via `GetNamedPipeClientProcessId`.
    pub fn peer_pid(pipe: &NamedPipeServer) -> Option<u32> {
        let mut pid: u32 = 0;
        // Safety: `pipe.as_raw_handle()` is a valid connected named pipe handle.
        let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) };
        (ok != 0 && pid != 0).then_some(pid)
    }
}
