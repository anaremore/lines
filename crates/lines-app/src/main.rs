//! The public `lines` binary: the app with the built-in sources only (decision 0020).
//! A GUI program on Windows (no console window on a double-click); `lines_app::run` attaches
//! to the terminal it was started from, or opens one with `--console`.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    lines_app::run(lines_app::Extensions::new())
}
