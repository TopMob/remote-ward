pub mod dxgi;
pub mod error;
pub mod session;
pub mod wgc;

pub use dxgi::{AcquiredFrame, AdapterInfo, DxgiCapturer};
pub use error::CaptureError;
pub use session::{CaptureBackend, OnBackendFrameCallback, ScreenCaptureSession};
pub use wgc::{OnFrameCallback, WgcCaptureSession};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enumerate_adapters() {
        let adapters = DxgiCapturer::enumerate_adapters().expect("enumerate adapters failed");
        for a in &adapters {
            println!(
                "Adapter: {} (VRAM: {} MB)",
                a.description,
                a.dedicated_video_memory / 1024 / 1024
            );
        }
        assert!(!adapters.is_empty());
    }
}
