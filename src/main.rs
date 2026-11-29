//! Discord Mute Sync: mirrors the Windows microphone mute into Discord.
//!
//! Runs as a tray app by default; `--setup` opens the setup window.
#![windows_subsystem = "windows"]

mod audio;
mod config;
mod discord;
mod log;
mod setup;
mod tray;

use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let result = if std::env::args().skip(1).any(|arg| arg == "--setup") {
        setup::run()
    } else {
        tray::run()
    };
    if let Err(err) = result {
        log!("fatal: {err:#}");
    }
}
