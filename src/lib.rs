mod add_model;
mod audio;
mod config;
mod dictation;
mod paste;
mod provider;
mod render;
mod review;
mod scribe;
mod settings_ui;
mod startup;
mod state;
mod stumbles;
mod training;
mod voice;
mod win32;

pub use add_model::run as add_model;
pub use render::dump_preview_states as save_preview;

use std::process::ExitCode;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    unsafe {
        let handle = CreateMutexW(None, false, w!("Local\\EchoSpeechToTextSingleInstance_v1")).ok()?;
        let already_running = GetLastError() == ERROR_ALREADY_EXISTS;
        let guard = SingleInstanceGuard(handle);
        (!already_running).then_some(guard)
    }
}

/// Echo itself: an icon in the tray, and a pill when it is called for.
pub fn run() -> ExitCode {
    // Before the first window, or everything would be blurry on a scaled screen.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let Some(_guard) = acquire_single_instance() else {
        // Another one is in the tray already.
        return ExitCode::SUCCESS;
    };
    if let Err(err) = win32::run_app() {
        eprintln!("Echo failed to start: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
