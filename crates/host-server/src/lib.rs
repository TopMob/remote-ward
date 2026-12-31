pub mod audio;
pub mod audio_capture;
pub mod bench;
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

pub fn decompress_bounded_zstd(input: &[u8], exact_len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    if exact_len == 0 || input.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid zstd buffer length",
        ));
    }
    let limit = (exact_len as u64).checked_add(1).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "zstd length overflow")
    })?;
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    if exact_len <= (1 << 20) {
        decoder.window_log_max(20)?;
    }
    let mut out = Vec::with_capacity(exact_len.min(64 * 1024));
    decoder.take(limit).read_to_end(&mut out)?;
    if out.len() > exact_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "zstd output exceeds expected size",
        ));
    }
    if out.len() != exact_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "zstd output length mismatch",
        ));
    }
    Ok(out)
}

pub fn init_dpi() {
    use windows::Win32::UI::HiDpi::*;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
