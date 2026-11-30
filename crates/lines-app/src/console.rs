//! The console on Windows. `lines.exe` is a GUI-subsystem program, so a double-click or a
//! shortcut starts it with no console window. [`attach`] runs first in [`crate::run`] and gives
//! the process somewhere to print when that is wanted:
//!
//! - started from a terminal (cmd, PowerShell, Windows Terminal) with nothing redirected: it
//!   attaches to that terminal's console, so `--help`, `--version`, `--headless`, `--bench` and
//!   the logs print there. The shell does not wait for a GUI program, so its prompt comes back
//!   at once and the output follows it.
//! - `--console`: a new console window of its own, for the logs (a shortcut to
//!   `lines.exe --console`). Closing that window closes Lines.
//! - a standard handle the parent redirected (a pipe, a file: `lines mcp` under an AI client,
//!   `lines --help | more`, `> file`) is kept exactly as given; only missing ones are filled.
//!
//! Ctrl+C in an attached console is ignored: the shell's prompt is back, so the keystroke is
//! meant for the shell. Elsewhere [`attach`] does nothing.

// The decision is Windows-only in use; it is built and tested everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::OsString;

/// The flag that asks for a console window of Lines' own.
pub const FLAG: &str = "--console";

/// What to do about the console at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Every standard handle is in place: touch nothing.
    Leave,
    /// Some standard handle is missing: attach to the parent's console if it has one.
    AttachParent,
    /// `--console`: open a new console window.
    Alloc,
}

/// The startup decision. `present` is, for stdin, stdout and stderr, whether the process was
/// given a usable handle (redirected by the parent, or inherited).
pub fn plan(wants_console: bool, present: [bool; 3]) -> Plan {
    if wants_console {
        Plan::Alloc
    } else if present.contains(&false) {
        Plan::AttachParent
    } else {
        Plan::Leave
    }
}

/// Whether the command line asks for `--console` (before any `--`).
pub fn wants_console(args: &[OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| a.as_os_str() != "--")
        .any(|a| a.as_os_str() == FLAG)
}

/// Set up the console for this run (see the module docs). Call before anything prints.
pub fn attach(args: &[OsString]) {
    #[cfg(windows)]
    win::attach(wants_console(args));
    #[cfg(not(windows))]
    let _ = args;
}

#[cfg(windows)]
mod win {
    use super::{Plan, plan};
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_UNKNOWN, GetFileType,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode, SetStdHandle,
    };

    const STD: [STD_HANDLE; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];

    /// A handle the process can use: set, and naming a file, pipe or character device.
    fn usable(h: HANDLE) -> bool {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return false;
        }
        // SAFETY: `h` is a handle value from `GetStdHandle`; `GetFileType` only queries it.
        unsafe { GetFileType(h) != FILE_TYPE_UNKNOWN || GetLastError() == NO_ERROR }
    }

    pub(super) fn attach(wants_console: bool) {
        // SAFETY: plain Win32 calls on this process's standard handles and console; every
        // handle passed is one the system returned, and failures leave the process as it was.
        unsafe {
            let given = STD.map(|s| GetStdHandle(s));
            // Judged once, before attaching: a new console handle may reuse a stale value.
            let present = given.map(usable);
            let plan = plan(wants_console, present);
            let ok = match plan {
                Plan::Leave => return,
                Plan::AttachParent => AttachConsole(ATTACH_PARENT_PROCESS) != 0,
                Plan::Alloc => AllocConsole() != 0,
            };
            if !ok {
                return;
            }
            // Ctrl+C there is for the shell (or a copy in the log window), not for Lines.
            SetConsoleCtrlHandler(None, 1);
            // Attaching may replace the standard handles: put back every one the parent gave,
            // and point only the missing ones at the console.
            for (i, &which) in STD.iter().enumerate() {
                if present[i] {
                    SetStdHandle(which, given[i]);
                    continue;
                }
                let name: Vec<u16> = if i == 0 { "CONIN$\0" } else { "CONOUT$\0" }
                    .encode_utf16()
                    .collect();
                let con = CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                );
                if con == INVALID_HANDLE_VALUE {
                    continue;
                }
                if i > 0 && plan == Plan::Alloc {
                    // The logs' colors: a new console window doesn't read ANSI escapes until
                    // asked to. (A shell's console keeps its own mode.)
                    let mut mode = 0;
                    if GetConsoleMode(con, &mut mode) != 0 {
                        SetConsoleMode(con, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
                    }
                }
                SetStdHandle(which, con);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn double_click_has_no_handles_and_no_parent_console() {
        // Explorer gives a GUI program no standard handles: try the parent's console (there is
        // none, so the attach fails and nothing changes).
        assert_eq!(plan(false, [false; 3]), Plan::AttachParent);
    }

    #[test]
    fn redirected_handles_are_left_alone() {
        // `lines mcp` under an AI client, `lines --help | more`, `> file`, cargo test.
        assert_eq!(plan(false, [true; 3]), Plan::Leave);
    }

    #[test]
    fn one_missing_handle_attaches() {
        // e.g. an MCP client that pipes stdin/stdout and gives no stderr.
        assert_eq!(plan(false, [true, true, false]), Plan::AttachParent);
        assert_eq!(plan(false, [false, true, true]), Plan::AttachParent);
    }

    #[test]
    fn console_flag_always_opens_a_window() {
        assert_eq!(plan(true, [false; 3]), Plan::Alloc);
        assert_eq!(plan(true, [true; 3]), Plan::Alloc);
    }

    #[test]
    fn console_flag_is_found_before_a_separator_only() {
        assert!(wants_console(&args(&["lines", "--console"])));
        assert!(wants_console(&args(&[
            "lines",
            "--source",
            "mock",
            "--console"
        ])));
        assert!(!wants_console(&args(&["lines"])));
        assert!(
            !wants_console(&args(&["--console"])),
            "argv[0] is the program"
        );
        assert!(!wants_console(&args(&["lines", "--", "--console"])));
        assert!(!wants_console(&args(&["lines", "--consoles"])));
    }
}
