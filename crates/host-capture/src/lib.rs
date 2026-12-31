use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;

pub mod dxgi;
pub mod error;
pub mod session;
pub mod wgc;

pub use dxgi::{
    AcquiredFrame, AdapterInfo, CapturedCursorShape, CursorUpdate, CursorUpdateCallback,
    DxgiCapturer, MAX_CURSOR_DIM,
};
pub use error::CaptureError;
pub use session::{
    CaptureBackend, OnBackendFrameCallback, ScreenCaptureSession, TimedBackendCallback,
};
pub use wgc::{OnFrameCallback, WgcCaptureSession};

pub(crate) const MAX_CONSECUTIVE_CALLBACK_ERRORS: u32 = 5;
const NO_FRAME_YET: u64 = u64::MAX;

static QPC_FREQUENCY: OnceLock<i64> = OnceLock::new();

fn cached_qpc_frequency() -> Option<i64> {
    if let Some(&hz) = QPC_FREQUENCY.get() {
        return (hz > 0).then_some(hz);
    }
    let mut hz = 0i64;
    // SAFETY: `hz` refers to a valid writable `i64` for the duration of the call.
    let ok =
        unsafe { windows::Win32::System::Performance::QueryPerformanceFrequency(&mut hz) }.is_ok();
    if ok && hz > 0 {
        let _ = QPC_FREQUENCY.set(hz);
        Some(hz)
    } else {
        None
    }
}

pub(crate) fn rect_dimensions(rc: RECT) -> Option<(i32, i32, u32, u32)> {
    let w = i64::from(rc.right).checked_sub(i64::from(rc.left))?;
    let h = i64::from(rc.bottom).checked_sub(i64::from(rc.top))?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let width = u32::try_from(w).ok()?;
    let height = u32::try_from(h).ok()?;
    Some((rc.left, rc.top, width, height))
}

pub(crate) struct CallbackFailureTracker {
    consecutive: u32,
    threshold: u32,
}

impl CallbackFailureTracker {
    pub(crate) fn new(threshold: u32) -> Self {
        Self {
            consecutive: 0,
            threshold: threshold.max(1),
        }
    }

    pub(crate) fn record_ok(&mut self) {
        self.consecutive = 0;
    }

    pub(crate) fn record_err(&mut self) -> (u32, bool) {
        self.consecutive = self.consecutive.saturating_add(1);
        (self.consecutive, self.consecutive >= self.threshold)
    }
}

pub(crate) struct LastFrameHeartbeat {
    started_at: Instant,
    last_offset_ms: AtomicU64,
}

impl LastFrameHeartbeat {
    pub(crate) fn new() -> Self {
        Self {
            started_at: Instant::now(),
            last_offset_ms: AtomicU64::new(NO_FRAME_YET),
        }
    }

    pub(crate) fn mark(&self) {
        let offset = u64::try_from(self.started_at.elapsed().as_millis())
            .unwrap_or(NO_FRAME_YET - 1)
            .min(NO_FRAME_YET - 1);
        self.last_offset_ms.store(offset, Ordering::Release);
    }

    pub(crate) fn elapsed(&self) -> Option<Duration> {
        let offset = self.last_offset_ms.load(Ordering::Acquire);
        if offset == NO_FRAME_YET {
            return None;
        }
        Some(
            self.started_at
                .elapsed()
                .saturating_sub(Duration::from_millis(offset)),
        )
    }
}

/// Local clock only. WGC uses 100 ns units, DXGI uses raw QPC ticks.
#[derive(Clone, Copy)]
pub enum FrameTime {
    Wgc(i64),
    Dxgi(i64),
}

impl FrameTime {
    fn clock() -> Option<(i64, i64)> {
        use windows::Win32::System::Performance::QueryPerformanceCounter;
        let hz = cached_qpc_frequency()?;
        let mut now = 0i64;
        // SAFETY: `now` refers to a valid writable `i64` for the duration of the call.
        unsafe { QueryPerformanceCounter(&mut now).ok()? };
        Some((now, hz))
    }

    fn wgc_at_arrival(timestamp: i64, clock: Option<(i64, i64)>) -> Self {
        let Some((ticks, hz)) = clock else {
            return Self::Wgc(timestamp);
        };
        let arrival =
            (i128::from(ticks) * 10_000_000 / i128::from(hz)).min(i128::from(i64::MAX)) as i64;
        Self::Wgc(if timestamp > 0 {
            timestamp.min(arrival)
        } else {
            arrival
        })
    }

    pub fn age_us(self) -> u32 {
        Self::clock().map_or(0, |(now, hz)| self.elapsed_us(now, hz))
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
        let delta = micros(now).saturating_sub(start);
        if delta <= 0 {
            0
        } else {
            u32::try_from(delta).unwrap_or(u32::MAX)
        }
    }
}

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

    #[test]
    fn wgc_future_or_missing_time_keeps_deferred_capture_delay() {
        let arrival = Some((24_000_000, 24_000_000));
        for timestamp in [0, -1, 10_107_400] {
            let frame = FrameTime::wgc_at_arrival(timestamp, arrival);
            assert_eq!(frame.elapsed_us(24_480_000, 24_000_000), 20_000);
        }
        let frame = FrameTime::wgc_at_arrival(9_900_000, arrival);
        assert_eq!(frame.elapsed_us(24_480_000, 24_000_000), 30_000);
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

    #[test]
    fn frame_time_saturates_large_deltas_and_rejects_invalid_frequency() {
        let huge_delta_ticks = i64::from(u32::MAX) + 5_000_000;
        assert_eq!(
            FrameTime::Dxgi(1).elapsed_us(huge_delta_ticks, 1_000_000),
            u32::MAX
        );
        assert_eq!(
            FrameTime::Wgc(10).elapsed_us(huge_delta_ticks, 1_000_000),
            u32::MAX
        );
        assert_eq!(FrameTime::Dxgi(10).elapsed_us(20, 0), 0);
        assert_eq!(FrameTime::Wgc(10).elapsed_us(20, -100), 0);
    }

    #[test]
    fn rect_dimensions_validates_bounds_without_overflow() {
        assert_eq!(
            rect_dimensions(RECT {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            }),
            Some((-1920, 0, 1920, 1080))
        );
        assert_eq!(
            rect_dimensions(RECT {
                left: 100,
                top: 0,
                right: 100,
                bottom: 500,
            }),
            None
        );
        assert_eq!(
            rect_dimensions(RECT {
                left: 200,
                top: 0,
                right: 100,
                bottom: 500,
            }),
            None
        );
        assert_eq!(
            rect_dimensions(RECT {
                left: i32::MIN,
                top: 0,
                right: i32::MAX,
                bottom: 100,
            }),
            Some((i32::MIN, 0, u32::MAX, 100))
        );
    }

    #[test]
    fn callback_failure_tracker_resets_and_trips_at_threshold() {
        let mut tracker = CallbackFailureTracker::new(3);
        assert_eq!(tracker.record_err(), (1, false));
        assert_eq!(tracker.record_err(), (2, false));
        tracker.record_ok();
        assert_eq!(tracker.record_err(), (1, false));
        assert_eq!(tracker.record_err(), (2, false));
        assert_eq!(tracker.record_err(), (3, true));
    }

    #[test]
    fn last_frame_heartbeat_tracks_first_and_subsequent_frames() {
        let hb = LastFrameHeartbeat::new();
        assert!(hb.elapsed().is_none());
        hb.mark();
        let age = hb.elapsed().expect("heartbeat must be set after mark");
        assert!(age < Duration::from_secs(5));
    }
}
