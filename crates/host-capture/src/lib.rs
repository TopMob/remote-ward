pub mod dxgi;
pub mod error;
pub mod session;
pub mod wgc;

pub use dxgi::{AcquiredFrame, AdapterInfo, DxgiCapturer};
pub use error::CaptureError;
pub use session::{
    CaptureBackend, OnBackendFrameCallback, ScreenCaptureSession, TimedBackendCallback,
};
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

/// Local clock only. WGC uses 100 ns units, DXGI uses raw QPC ticks.
#[derive(Clone, Copy)]
pub enum FrameTime {
    Wgc(i64),
    Dxgi(i64),
}

impl FrameTime {
    pub fn age_us(self) -> u32 {
        use windows::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let (mut now, mut hz) = (0, 0);
        // SAFETY: both output pointers refer to writable i64 values.
        unsafe {
            if QueryPerformanceFrequency(&mut hz).is_err()
                || QueryPerformanceCounter(&mut now).is_err()
            {
                return 0;
            }
        }
        self.elapsed_us(now, hz)
    }
    fn elapsed_us(self, now: i64, hz: i64) -> u32 {
        if hz <= 0 {
            return 0;
        }
        let micros = |ticks: i64| i128::from(ticks) * 1_000_000 / i128::from(hz);
        let start = match self {
            Self::Dxgi(ticks) if ticks > 0 => micros(ticks),
            Self::Wgc(time) if time > 0 => i128::from(time) / 10,
            _ => return 0,
        };
        u32::try_from(micros(now) - start).unwrap_or(0)
    }
}

#[test]
fn timestamps_share_timebase_at_nonstandard_qpc_frequency() {
    assert_eq!(
        FrameTime::Dxgi(24_000_000).elapsed_us(24_024_000, 24_000_000),
        1000
    );
    assert_eq!(
        FrameTime::Wgc(10_000_000).elapsed_us(24_024_000, 24_000_000),
        1000
    );
    assert_eq!(FrameTime::Dxgi(0).elapsed_us(24_024_000, 24_000_000), 0);
    assert_eq!(
        FrameTime::Wgc(20_000_000).elapsed_us(24_024_000, 24_000_000),
        0
    );
}
