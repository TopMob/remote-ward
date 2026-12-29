pub mod audio;
pub mod audio_capture;
pub mod clipboard;
pub mod credentials;
pub mod mic_output;
pub mod server;
pub mod transfer;
pub mod virtual_display;

pub use audio_capture::WasapiAudioCapture;
pub use host_capture;
pub use host_input;
pub use mic_output::VirtualMicPlayer;
pub use server::{HostConfig, RemoteWardHost, ServerState};

pub fn init_dpi() {
    use windows::Win32::UI::HiDpi::*;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
