use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface as WinInterface;
use windows::Win32::Graphics::Direct3D11::{ID3D11DeviceContext, ID3D11Multithread};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
};

use crate::error::CaptureError;

pub type OnFrameCallback = Arc<
    dyn Fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            u32,
            u32,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

pub(crate) type TimedFrameCallback = Arc<
    dyn Fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            u32,
            u32,
            crate::FrameTime,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

struct WgcFlags {
    callback: TimedFrameCallback,
    closed: Arc<AtomicBool>,
}

struct WgcCaptureHandler {
    callback: TimedFrameCallback,
    closed: Arc<AtomicBool>,
    last_warn_at: Option<Instant>,
}

impl GraphicsCaptureApiHandler for WgcCaptureHandler {
    type Flags = WgcFlags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        use capture_core::Interface as CaptureInterface;
        let raw_ctx = ctx.device_context.as_raw();
        // SAFETY: `ctx.device_context` is alive for the duration of `new`; we borrow it
        // solely to enable D3D11 immediate-context multithread protection before capture starts.
        let d3d_ctx = unsafe { ID3D11DeviceContext::from_raw_borrowed(&raw_ctx) }
            .ok_or("missing WGC context")?;
        let multithread = d3d_ctx.cast::<ID3D11Multithread>()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                return Err("unprotected WGC context".into());
            }
        }
        Ok(Self {
            callback: ctx.flags.callback,
            closed: ctx.flags.closed,
            last_warn_at: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let width = frame.width();
        let height = frame.height();
        use capture_core::Interface;
        let texture_raw = frame.as_raw_texture().as_raw();
        let device_raw = frame.device().as_raw();

        let timestamp = crate::FrameTime::Wgc(frame.timestamp().map_or(0, |time| time.Duration));
        if let Err(e) = (self.callback)(texture_raw, device_raw, width, height, timestamp) {
            let now = Instant::now();
            let should_warn = self
                .last_warn_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(2));
            if should_warn {
                self.last_warn_at = Some(now);
                tracing::warn!("Ошибка в колбэке кадра WGC: {:?}", e);
            } else {
                tracing::trace!("Ошибка в колбэке кадра WGC: {:?}", e);
            }
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.closed.store(true, Ordering::SeqCst);
        tracing::info!("WGC Capture session closed");
        Ok(())
    }
}

/// Управляемая сессия аппаратного захвата экрана через Windows Graphics Capture (WGC)
pub struct WgcCaptureSession {
    capture_control:
        Option<CaptureControl<WgcCaptureHandler, Box<dyn std::error::Error + Send + Sync>>>,
    closed: Arc<AtomicBool>,
    pub width: u32,
    pub height: u32,
}

impl WgcCaptureSession {
    /// Запрос границ монитора `(origin_x, origin_y, width, height)` по Win32 `HMONITOR`.
    pub fn query_monitor_bounds(hmonitor: HMONITOR) -> Option<(i32, i32, u32, u32)> {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `mi` инициализирован корректным `cbSize`, `GetMonitorInfoW` безопасен для любого HMONITOR.
        let ok = unsafe { GetMonitorInfoW(hmonitor, &mut mi) }.as_bool();
        if !ok {
            return None;
        }
        let rc = mi.rcMonitor;
        let w = (rc.right - rc.left).unsigned_abs();
        let h = (rc.bottom - rc.top).unsigned_abs();
        if w == 0 || h == 0 {
            return None;
        }
        Some((rc.left, rc.top, w, h))
    }

    fn resolve_wgc_monitor(monitor_index: usize) -> Result<Monitor, CaptureError> {
        let all_monitors = Monitor::enumerate().ok();
        if let Some(ref list) = all_monitors {
            if monitor_index < list.len() {
                return Ok(list[monitor_index]);
            } else if !list.is_empty() {
                return Err(CaptureError::OutputNotFound(monitor_index as u32));
            }
        }
        Monitor::primary()
            .map_err(|e| CaptureError::InitializationFailed(format!("Монитор не найден: {:?}", e)))
    }

    /// Получить Win32 `HMONITOR` для указанного индекса монитора в порядке `EnumDisplayMonitors`.
    pub fn monitor_hmonitor(monitor_index: usize) -> Option<HMONITOR> {
        Self::resolve_wgc_monitor(monitor_index)
            .ok()
            .map(|m| HMONITOR(m.as_raw_hmonitor()))
    }

    /// Получить виртуальные координаты `(origin_x, origin_y, width, height)` через `GetMonitorInfoW`.
    pub fn monitor_region(monitor_index: usize) -> Option<(i32, i32, u32, u32)> {
        let hmon = Self::monitor_hmonitor(monitor_index)?;
        Self::query_monitor_bounds(hmon)
    }

    /// Получить список всех доступных мониторов системы (индекс, ширина, высота)
    pub fn enumerate_monitors() -> Result<Vec<(usize, u32, u32)>, CaptureError> {
        let monitors = Monitor::enumerate().map_err(|e| {
            CaptureError::InitializationFailed(format!("Ошибка перечисления мониторов: {:?}", e))
        })?;
        let mut result = Vec::with_capacity(monitors.len());
        for (i, m) in monitors.into_iter().enumerate() {
            let bounds = Self::query_monitor_bounds(HMONITOR(m.as_raw_hmonitor()));
            let w = m
                .width()
                .ok()
                .or_else(|| bounds.map(|b| b.2))
                .unwrap_or(1920);
            let h = m
                .height()
                .ok()
                .or_else(|| bounds.map(|b| b.3))
                .unwrap_or(1080);
            result.push((i, w, h));
        }
        Ok(result)
    }

    /// Запуск сессии захвата основного дисплея с передачей каждого готового GPU кадра в колбэк
    pub fn start<F>(callback: F) -> Result<Self, CaptureError>
    where
        F: Fn(
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
                u32,
                u32,
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
            + Send
            + Sync
            + 'static,
    {
        Self::start_monitor(0, true, callback)
    }

    /// Запуск сессии захвата конкретного монитора с выбором захвата курсора
    pub fn start_monitor<F>(
        monitor_index: usize,
        with_cursor: bool,
        callback: F,
    ) -> Result<Self, CaptureError>
    where
        F: Fn(
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
                u32,
                u32,
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
            + Send
            + Sync
            + 'static,
    {
        Self::start_timed(
            monitor_index,
            with_cursor,
            Arc::new(move |tex, dev, w, h, _| callback(tex, dev, w, h)),
        )
    }
    pub(crate) fn start_timed(
        monitor_index: usize,
        with_cursor: bool,
        cb_arc: TimedFrameCallback,
    ) -> Result<Self, CaptureError> {
        let monitor = Self::resolve_wgc_monitor(monitor_index)?;
        let bounds = Self::query_monitor_bounds(HMONITOR(monitor.as_raw_hmonitor()));
        let width = monitor
            .width()
            .ok()
            .or_else(|| bounds.map(|b| b.2))
            .ok_or_else(|| {
                CaptureError::InitializationFailed("Не удалось определить ширину монитора".into())
            })?;
        let height = monitor
            .height()
            .ok()
            .or_else(|| bounds.map(|b| b.3))
            .ok_or_else(|| {
                CaptureError::InitializationFailed("Не удалось определить высоту монитора".into())
            })?;

        let closed = Arc::new(AtomicBool::new(false));

        let cursor_setting = if with_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        let settings = Settings::new(
            monitor,
            cursor_setting,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            WgcFlags {
                callback: cb_arc,
                closed: Arc::clone(&closed),
            },
        );

        let capture_control = WgcCaptureHandler::start_free_threaded(settings).map_err(|e| {
            CaptureError::InitializationFailed(format!("Ошибка старта WGC: {:?}", e))
        })?;

        Ok(Self {
            capture_control: Some(capture_control),
            closed,
            width,
            height,
        })
    }

    /// Проверяет, был ли вызван `on_closed` или завершился поток WGC-сессии.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self
                .capture_control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
    }

    /// Остановка сессии захвата
    pub fn stop(&mut self) {
        if let Some(control) = self.capture_control.take() {
            let _ = control.stop();
        }
    }
}

impl Drop for WgcCaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wgc_handler_on_closed_sets_flag() {
        let closed = Arc::new(AtomicBool::new(false));
        let mut handler = WgcCaptureHandler {
            callback: Arc::new(|_, _, _, _, _| Ok(())),
            closed: Arc::clone(&closed),
            last_warn_at: None,
        };
        assert!(!closed.load(Ordering::Acquire));
        handler.on_closed().expect("on_closed must succeed");
        assert!(closed.load(Ordering::Acquire));
    }
}
