//! The `lines` binary's standard streams when a parent pipes them (`console.rs`): on Windows the
//! exe is GUI-subsystem, and a redirected handle must reach the app untouched (`lines mcp`'s
//! JSON-RPC stdio is tested in `mcp_cli.rs`; `--help | more` and `> file` here).

use std::process::{Command, Stdio};

fn lines(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lines"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn lines")
}

#[test]
fn help_and_version_print_to_a_piped_stdout() {
    let help = lines(&["--help"]);
    assert!(help.status.success(), "{:?}", help.status);
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("--console"),
        "--help lists --console:\n{text}"
    );
    assert!(text.contains("--source"));

    let version = lines(&["--version"]);
    assert!(version.status.success());
    let text = String::from_utf8_lossy(&version.stdout);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}

#[test]
fn usage_errors_reach_a_piped_stderr_with_exit_2() {
    let out = lines(&["--no-such-flag"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--no-such-flag"));
}

#[test]
fn version_writes_to_a_redirected_file() {
    let dir = lines_core::scratch::Scratch::new("console-cli");
    let path = dir.join("version.txt");
    let file = std::fs::File::create(&path).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_lines"))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}

/// No console window on a double-click: the PE header's subsystem is Windows GUI (2), not
/// console (3). `main.rs`'s `windows_subsystem` attribute.
#[cfg(windows)]
#[test]
fn the_exe_is_gui_subsystem() {
    let bytes = std::fs::read(env!("CARGO_BIN_EXE_lines")).unwrap();
    let pe = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&bytes[pe..pe + 4], b"PE\0\0");
    // Optional header starts after the 4-byte signature and the 20-byte file header;
    // `Subsystem` is at offset 68 in it (PE32 and PE32+ alike).
    let at = pe + 24 + 68;
    let subsystem = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    assert_eq!(subsystem, 2, "IMAGE_SUBSYSTEM_WINDOWS_GUI");
}

/// The attach path keeps what the parent gave: started with stdout piped and stdin/stderr
/// missing, from a process that has a console, Lines attaches to that console for the missing
/// handles only. Its `--version` must still reach the pipe, and a usage error (stderr) the
/// console. `std::process::Command` always passes all three handles, so a helper (this test
/// re-run with `LINES_CONSOLE_HELPER`, in a hidden console of its own) starts Lines with
/// `CreateProcessW` and prints its console's text after a `CONSOLE:` marker.
#[cfg(windows)]
#[test]
fn attach_keeps_piped_handles() {
    if std::env::var_os("LINES_CONSOLE_HELPER").is_some() {
        helper::run();
        return;
    }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "attach_keeps_piped_handles",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LINES_CONSOLE_HELPER", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (piped, console) = text
        .split_once("CONSOLE:")
        .expect("helper printed its console");
    let version = env!("CARGO_PKG_VERSION");
    assert!(piped.contains(version), "stdout stayed the pipe:\n{text}");
    assert!(
        !console.contains(version),
        "stdout not moved to the console:\n{text}"
    );
    assert!(
        console.contains("--no-such-flag"),
        "stderr went to the console:\n{text}"
    );
}

#[cfg(windows)]
mod helper {
    use std::io::Write;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, COORD, GetConsoleScreenBufferInfo, GetStdHandle,
        ReadConsoleOutputCharacterW, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, INFINITE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOW, WaitForSingleObject,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Start `lines <arg>` with only stdout given (or nothing), wait, return its exit code.
    fn spawn(arg: &str, stdout: HANDLE) -> u32 {
        let mut cmd = wide(&format!("\"{}\" {arg}", env!("CARGO_BIN_EXE_lines")));
        // SAFETY: zeroed STARTUPINFOW/PROCESS_INFORMATION are valid; handles are ours.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.dwFlags = STARTF_USESTDHANDLES;
            si.hStdInput = std::ptr::null_mut();
            si.hStdOutput = stdout;
            si.hStdError = std::ptr::null_mut();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            assert_ne!(
                CreateProcessW(
                    std::ptr::null(),
                    cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    &si,
                    &mut pi,
                ),
                0,
                "CreateProcessW"
            );
            WaitForSingleObject(pi.hProcess, INFINITE);
            let mut code = 0;
            GetExitCodeProcess(pi.hProcess, &mut code);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            code
        }
    }

    pub fn run() {
        // SAFETY: Win32 calls on this process's own handles and console.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            SetHandleInformation(out, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            std::io::stdout().flush().unwrap();
            assert_eq!(spawn("--version", out), 0);
            assert_eq!(spawn("--no-such-flag", std::ptr::null_mut()), 2);
            let con = CreateFileW(
                wide("CONOUT$").as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            assert_ne!(con, INVALID_HANDLE_VALUE, "the helper has a console");
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            assert_ne!(GetConsoleScreenBufferInfo(con, &mut info), 0);
            let width = info.dwSize.X as usize;
            let cells = width * (info.dwCursorPosition.Y as usize + 1);
            let mut buf = vec![0u16; cells];
            let mut read = 0;
            ReadConsoleOutputCharacterW(
                con,
                buf.as_mut_ptr(),
                cells as u32,
                COORD { X: 0, Y: 0 },
                &mut read,
            );
            CloseHandle(con);
            let mut stdout = std::io::stdout();
            writeln!(stdout, "CONSOLE:").unwrap();
            for row in buf[..read as usize].chunks(width.max(1)) {
                writeln!(stdout, "{}", String::from_utf16_lossy(row).trim_end()).unwrap();
            }
        }
    }
}
