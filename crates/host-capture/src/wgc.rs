use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::Interface as WinInterface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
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
use crate::{
    rect_dimensions, CallbackFailureTracker, LastFrameHeartbeat, MAX_CONSECUTIVE_CALLBACK_ERRORS,
};

/// Callback invoked for each captured frame.
///
/// # Safety contract
/// The two raw pointers borrow the capture texture (`ID3D11Texture2D`) and owning device
/// (`ID3D11Device`) only for the duration of the call; callers must not store them past return
/// or take ownership.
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

struct FrameRateGate {
    fps: Option<Arc<AtomicU32>>,
    next_due: Option<Instant>,
}

impl FrameRateGate {
    fn new(fps: Option<Arc<AtomicU32>>) -> Self {
        Self {
            fps,
            next_due: None,
        }
    }

    fn current_interval(&self) -> Option<Duration> {
        self.fps
            .as_ref()
            .map(|rate| Duration::from_secs(1) / rate.load(Ordering::Acquire).max(1))
    }

    fn remaining(&mut self, now: Instant) -> Duration {
        let (Some(due), Some(interval)) = (self.next_due, self.current_interval()) else {
            return Duration::ZERO;
        };
        let deadline = due.min(now + interval);
        self.next_due = Some(deadline);
        deadline.saturating_duration_since(now)
    }

    fn decide(&mut self, now: Instant) -> Result<(), Duration> {
        let wait = self.remaining(now);
        if !wait.is_zero() {
            return Err(wait);
        }
        if let Some(interval) = self.current_interval() {
            let base = self
                .next_due
                .filter(|due| now.duration_since(*due) < interval)
                .unwrap_or(now);
            self.next_due = Some(base + interval);
        }
        Ok(())
    }
}

struct CachedTexture {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

struct SavedFrame {
    cached: CachedTexture,
    device: ID3D11Device,
    timestamp: crate::FrameTime,
}

struct PendingState<T = SavedFrame> {
    gate: FrameRateGate,
    pending: Option<T>,
    spare: Option<CachedTexture>,
    stopped: bool,
}

impl<T> PendingState<T> {
    fn take_due(&mut self, now: Instant) -> Option<T> {
        if self.stopped || self.pending.is_none() {
            return None;
        }
        self.gate.decide(now).ok()?;
        self.pending.take()
    }
}

struct SharedCallbackState {
    callback: TimedFrameCallback,
    closed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    heartbeat: Arc<LastFrameHeartbeat>,
    errors: Mutex<CallbackFailureTracker>,
    last_warn_at: Mutex<Option<Instant>>,
    emit_lock: Mutex<()>,
    pending: Mutex<PendingState>,
    wake: Condvar,
}

fn pending_texture_desc(src_desc: &D3D11_TEXTURE2D_DESC) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: src_desc.Width,
        Height: src_desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: src_desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

impl SharedCallbackState {
    fn new(
        callback: TimedFrameCallback,
        closed: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        heartbeat: Arc<LastFrameHeartbeat>,
        fps: Option<Arc<AtomicU32>>,
    ) -> Self {
        Self {
            callback,
            closed,
            stop,
            heartbeat,
            errors: Mutex::new(CallbackFailureTracker::new(MAX_CONSECUTIVE_CALLBACK_ERRORS)),
            last_warn_at: Mutex::new(None),
            emit_lock: Mutex::new(()),
            pending: Mutex::new(PendingState {
                gate: FrameRateGate::new(fps),
                pending: None,
                spare: None,
                stopped: false,
            }),
            wake: Condvar::new(),
        }
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut pending) = self.pending.lock() {
            pending.stopped = true;
            pending.pending = None;
            pending.spare = None;
        }
        self.wake.notify_all();
    }

    fn invoke_and_track(
        &self,
        texture_raw: *mut std::ffi::c_void,
        device_raw: *mut std::ffi::c_void,
        width: u32,
        height: u32,
        timestamp: crate::FrameTime,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match (self.callback)(texture_raw, device_raw, width, height, timestamp) {
            Ok(()) => {
                self.heartbeat.mark();
                if let Ok(mut errors) = self.errors.lock() {
                    errors.record_ok();
                }
                Ok(())
            }
            Err(e) => {
                let (count, should_close) = self
                    .errors
                    .lock()
                    .map(|mut errors| errors.record_err())
                    .unwrap_or((MAX_CONSECUTIVE_CALLBACK_ERRORS, true));
                if should_close {
                    tracing::error!(
                        consecutive_errors = count,
                        error = ?e,
                        "WGC callback failed repeatedly; closing session"
                    );
                    self.closed.store(true, Ordering::SeqCst);
                    self.signal_stop();
                    return Err(e);
                }
                let now = Instant::now();
                let should_warn = self
                    .last_warn_at
                    .lock()
                    .map(|mut prev| {
                        let warn = prev.is_none_or(|t| {
                            now.saturating_duration_since(t) >= Duration::from_secs(2)
                        });
                        if warn {
                            *prev = Some(now);
                        }
                        warn
                    })
                    .unwrap_or(true);
                if should_warn {
                    tracing::warn!("Ошибка в колбэке кадра WGC ({count}): {:?}", e);
                } else {
                    tracing::trace!("Ошибка в колбэке кадра WGC ({count}): {:?}", e);
                }
                Ok(())
            }
        }
    }

    fn store_pending_copy(
        guard: &mut PendingState,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        timestamp: crate::FrameTime,
    ) -> bool {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src` is a valid borrowed ID3D11Texture2D and `src_desc` is writable.
        unsafe { src.GetDesc(&mut src_desc) };
        if src_desc.Width == 0 || src_desc.Height == 0 {
            return false;
        }

        // Reuse the un-emitted pending texture first, otherwise take the spare texture so the
        // flusher never races with a GPU copy into the texture it is currently emitting.
        let candidate = guard
            .pending
            .take()
            .map(|saved| saved.cached)
            .or_else(|| guard.spare.take());
        let cached = match candidate {
            Some(c)
                if c.width == src_desc.Width
                    && c.height == src_desc.Height
                    && c.format == src_desc.Format =>
            {
                c
            }
            _ => {
                let desc = pending_texture_desc(&src_desc);
                let mut created: Option<ID3D11Texture2D> = None;
                // SAFETY: `device` is valid and `created` points to a local Option slot.
                let ok = unsafe { device.CreateTexture2D(&desc, None, Some(&mut created)) }.is_ok();
                if !ok {
                    return false;
                }
                let Some(texture) = created else {
                    return false;
                };
                CachedTexture {
                    texture,
                    width: src_desc.Width,
                    height: src_desc.Height,
                    format: src_desc.Format,
                }
            }
        };

        // SAFETY: `cached.texture` and `src` share dimensions and format on the same device.
        // The immediate context has multithread protection enabled during handler initialization.
        unsafe { context.CopyResource(&cached.texture, src) };

        guard.pending = Some(SavedFrame {
            cached,
            device: device.clone(),
            timestamp,
        });
        true
    }
}

fn spawn_wgc_flusher(shared: Arc<SharedCallbackState>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wgc-throttle-flush".into())
        .spawn(move || loop {
            {
                let mut guard = match shared.pending.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                loop {
                    if guard.stopped || shared.stop.load(Ordering::Acquire) {
                        return;
                    }
                    if guard.pending.is_none() {
                        guard = match shared.wake.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        continue;
                    };
                    let remaining = guard.gate.remaining(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let wait = remaining.min(Duration::from_millis(16));
                    let (next_guard, _) = match shared.wake.wait_timeout(guard, wait) {
                        Ok(res) => res,
                        Err(_) => return,
                    };
                    guard = next_guard;
                }
            };

            let emit_guard = match shared.emit_lock.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let saved = {
                let Ok(mut guard) = shared.pending.lock() else {
                    return;
                };
                let Some(saved) = guard.take_due(Instant::now()) else {
                    continue;
                };
                saved
            };
            if !shared.stop.load(Ordering::Acquire) {
                let tex_raw = saved.cached.texture.as_raw();
                let dev_raw = saved.device.as_raw();
                let _ = shared.invoke_and_track(
                    tex_raw,
                    dev_raw,
                    saved.cached.width,
                    saved.cached.height,
                    saved.timestamp,
                );
            }
            drop(emit_guard);

            if let Ok(mut guard) = shared.pending.lock() {
                if !guard.stopped && guard.spare.is_none() {
                    guard.spare = Some(saved.cached);
                }
            }
        })
}

struct WgcFlags {
    shared: Arc<SharedCallbackState>,
    current_size: Arc<(AtomicU32, AtomicU32)>,
}

struct WgcCaptureHandler {
    shared: Arc<SharedCallbackState>,
    current_size: Arc<(AtomicU32, AtomicU32)>,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
}

impl GraphicsCaptureApiHandler for WgcCaptureHandler {
    type Flags = WgcFlags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        use capture_core::Interface as CaptureInterface;
        let raw_ctx = ctx.device_context.as_raw();
        let raw_dev = ctx.device.as_raw();
        // SAFETY: `ctx.device_context` and `ctx.device` stay alive for `new`; borrowing them
        // lets us enable multithread protection and keep cloned COM references for trailing-edge
        // copies of throttled frames.
        let d3d_ctx = unsafe { ID3D11DeviceContext::from_raw_borrowed(&raw_ctx) }
            .ok_or("missing WGC context")?
            .clone();
        // SAFETY: `ctx.device` is alive for the duration of `new`.
        let d3d_dev = unsafe { ID3D11Device::from_raw_borrowed(&raw_dev) }
            .ok_or("missing WGC device")?
            .clone();
        let multithread = d3d_ctx.cast::<ID3D11Multithread>()?;
        // SAFETY: `multithread` is a valid interface queried from the newly created context
        // before capture callbacks start delivering frames.
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                return Err("unprotected WGC context".into());
            }
        }
        Ok(Self {
            shared: ctx.flags.shared,
            current_size: ctx.flags.current_size,
            d3d_device: d3d_dev,
            d3d_context: d3d_ctx,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let arrival = crate::FrameTime::clock();
        let width = frame.width();
        let height = frame.height();
        self.current_size.0.store(width, Ordering::Release);
        self.current_size.1.store(height, Ordering::Release);

        let timestamp = crate::FrameTime::wgc_at_arrival(
            frame.timestamp().map_or(0, |time| time.Duration),
            arrival,
        );
        {
            let Ok(mut pending) = self.shared.pending.lock() else {
                return Ok(());
            };
            if pending.stopped {
                return Ok(());
            }
            if pending.gate.decide(Instant::now()).is_err() {
                use capture_core::Interface;
                let raw_tex = frame.as_raw_texture().as_raw();
                // SAFETY: `frame` owns the underlying ID3D11Texture2D for the duration of this call.
                let copied =
                    unsafe { ID3D11Texture2D::from_raw_borrowed(&raw_tex) }.is_some_and(|tex| {
                        SharedCallbackState::store_pending_copy(
                            &mut pending,
                            &self.d3d_device,
                            &self.d3d_context,
                            tex,
                            timestamp,
                        )
                    });
                if copied {
                    drop(pending);
                    self.shared.wake.notify_one();
                    return Ok(());
                }
            }
            if let Some(old) = pending.pending.take() {
                pending.spare.get_or_insert(old.cached);
            }
        }

        let _emit_guard = match self.shared.emit_lock.lock() {
            Ok(g) => g,
            Err(_) => return Ok(()),
        };
        if self.shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }

        use capture_core::Interface;
        let texture_raw = frame.as_raw_texture().as_raw();
        let device_raw = frame.device().as_raw();

        if let Err(e) =
            self.shared
                .invoke_and_track(texture_raw, device_raw, width, height, timestamp)
        {
            capture_control.stop();
            return Err(e);
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.signal_stop();
        tracing::info!("WGC Capture session closed");
        Ok(())
    }
}

/// Управляемая сессия аппаратного захвата экрана через Windows Graphics Capture (WGC)
pub struct WgcCaptureSession {
    capture_control:
        Option<CaptureControl<WgcCaptureHandler, Box<dyn std::error::Error + Send + Sync>>>,
    shared: Arc<SharedCallbackState>,
    flusher: Option<JoinHandle<()>>,
    current_size: Arc<(AtomicU32, AtomicU32)>,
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
        rect_dimensions(mi.rcMonitor)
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
            let Some(w) = m
                .width()
                .ok()
                .filter(|&v| v > 0)
                .or_else(|| bounds.map(|b| b.2))
            else {
                continue;
            };
            let Some(h) = m
                .height()
                .ok()
                .filter(|&v| v > 0)
                .or_else(|| bounds.map(|b| b.3))
            else {
                continue;
            };
            result.push((i, w, h));
        }
        if result.is_empty() {
            return Err(CaptureError::OutputNotFound(0));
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
            None,
            Arc::new(move |tex, dev, w, h, _| callback(tex, dev, w, h)),
        )
    }

    pub(crate) fn start_timed(
        monitor_index: usize,
        with_cursor: bool,
        fps: Option<Arc<AtomicU32>>,
        cb_arc: TimedFrameCallback,
    ) -> Result<Self, CaptureError> {
        let monitor = Self::resolve_wgc_monitor(monitor_index)?;
        let bounds = Self::query_monitor_bounds(HMONITOR(monitor.as_raw_hmonitor()));
        let width = monitor
            .width()
            .ok()
            .filter(|&v| v > 0)
            .or_else(|| bounds.map(|b| b.2))
            .ok_or_else(|| {
                CaptureError::InitializationFailed("Не удалось определить ширину монитора".into())
            })?;
        let height = monitor
            .height()
            .ok()
            .filter(|&v| v > 0)
            .or_else(|| bounds.map(|b| b.3))
            .ok_or_else(|| {
                CaptureError::InitializationFailed("Не удалось определить высоту монитора".into())
            })?;

        let closed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat = Arc::new(LastFrameHeartbeat::new());
        let current_size = Arc::new((AtomicU32::new(width), AtomicU32::new(height)));
        let shared = Arc::new(SharedCallbackState::new(
            cb_arc,
            closed,
            stop,
            heartbeat,
            fps.clone(),
        ));
        let flusher = fps
            .as_ref()
            .map(|_| spawn_wgc_flusher(Arc::clone(&shared)))
            .transpose()
            .map_err(|e| CaptureError::InitializationFailed(format!("WGC flusher: {e}")))?;

        let cursor_setting = if with_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        // Keep OS MinimumUpdateInterval at Default because windows-capture 2.0 applies it only
        // once at startup and dynamic FPS changes happen at runtime. Rate throttling is enforced
        // in `FrameRateGate` with a trailing-edge copy so the final desktop update is preserved.
        let settings = Settings::new(
            monitor,
            cursor_setting,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            WgcFlags {
                shared: Arc::clone(&shared),
                current_size: Arc::clone(&current_size),
            },
        );

        let capture_control = WgcCaptureHandler::start_free_threaded(settings).map_err(|e| {
            shared.signal_stop();
            if let Some(handle) = flusher.as_ref() {
                handle.thread().unpark();
            }
            CaptureError::InitializationFailed(format!("Ошибка старта WGC: {:?}", e))
        });

        let capture_control = match capture_control {
            Ok(control) => control,
            Err(err) => {
                if let Some(handle) = flusher {
                    let _ = handle.join();
                }
                return Err(err);
            }
        };

        Ok(Self {
            capture_control: Some(capture_control),
            shared,
            flusher,
            current_size,
            width,
            height,
        })
    }

    pub fn current_size(&self) -> (u32, u32) {
        (
            self.current_size.0.load(Ordering::Acquire),
            self.current_size.1.load(Ordering::Acquire),
        )
    }

    pub fn time_since_last_frame(&self) -> Option<Duration> {
        self.shared.heartbeat.elapsed()
    }

    /// Проверяет, был ли вызван `on_closed`, достигнут порог ошибок или завершился поток WGC.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
            || self
                .capture_control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
    }

    /// Остановка сессии захвата
    pub fn stop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.signal_stop();
        if let Some(control) = self.capture_control.take() {
            let _ = control.stop();
        }
        if let Some(handle) = self.flusher.take() {
            let _ = handle.join();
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
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn pending_frame_supports_video_processor_and_compute_input() {
        let desc = pending_texture_desc(&D3D11_TEXTURE2D_DESC {
            Width: 2560,
            Height: 1440,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        });
        assert_eq!((desc.Width, desc.Height), (2560, 1440));
        assert_eq!(desc.Usage, D3D11_USAGE_DEFAULT);
        assert_ne!(desc.BindFlags & D3D11_BIND_RENDER_TARGET.0 as u32, 0);
        assert_ne!(desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32, 0);
    }

    fn make_shared(callback: TimedFrameCallback) -> (Arc<SharedCallbackState>, Arc<AtomicBool>) {
        let closed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat = Arc::new(LastFrameHeartbeat::new());
        let shared = Arc::new(SharedCallbackState::new(
            callback,
            Arc::clone(&closed),
            stop,
            heartbeat,
            None,
        ));
        (shared, closed)
    }

    #[test]
    fn test_wgc_handler_on_closed_sets_flag() {
        let (shared, closed) = make_shared(Arc::new(|_, _, _, _, _| Ok(())));
        assert!(!closed.load(Ordering::Acquire));
        shared.closed.store(true, Ordering::SeqCst);
        shared.signal_stop();
        assert!(closed.load(Ordering::Acquire));
        assert!(shared.stop.load(Ordering::Acquire));
    }

    #[test]
    fn wgc_repeated_callback_errors_close_session() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let (shared, closed) = make_shared(Arc::new(move |_, _, _, _, _| {
            calls_cb.fetch_add(1, Ordering::Relaxed);
            Err("fatal encoder error".into())
        }));
        for attempt in 1..MAX_CONSECUTIVE_CALLBACK_ERRORS {
            let res = shared.invoke_and_track(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                16,
                16,
                crate::FrameTime::Wgc(0),
            );
            assert!(res.is_ok(), "attempt {attempt} should still be tolerated");
            assert!(!closed.load(Ordering::Acquire));
        }
        let final_res = shared.invoke_and_track(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            16,
            16,
            crate::FrameTime::Wgc(0),
        );
        assert!(final_res.is_err());
        assert!(closed.load(Ordering::Acquire));
        assert!(shared.stop.load(Ordering::Acquire));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            MAX_CONSECUTIVE_CALLBACK_ERRORS as usize
        );
    }

    #[test]
    fn deferred_and_live_frames_share_one_deadline() {
        let start = Instant::now();
        let period = Duration::from_secs(1) / 60;
        let mut state = PendingState {
            gate: FrameRateGate::new(Some(Arc::new(AtomicU32::new(60)))),
            pending: None,
            spare: None,
            stopped: false,
        };
        assert!(state.gate.decide(start).is_ok());
        for tick in 1..=600 {
            let due = start + period * tick;
            assert!(state.gate.decide(due - Duration::from_micros(300)).is_err());
            state.pending = Some(tick);
            assert_eq!(state.take_due(due - Duration::from_micros(1)), None);
            if tick % 2 == 0 {
                assert!(state.gate.decide(due).is_ok());
                state.pending = None;
                assert_eq!(state.take_due(due), None);
            } else {
                assert_eq!(state.take_due(due), Some(tick));
                assert!(state.gate.decide(due + Duration::from_micros(100)).is_err());
            }
            assert_eq!(state.gate.next_due, Some(due + period));
        }
    }

    #[test]
    fn pending_frame_tracks_rate_changes_and_does_not_catch_up_after_stall() {
        let start = Instant::now();
        let fps = Arc::new(AtomicU32::new(15));
        let mut state = PendingState {
            gate: FrameRateGate::new(Some(fps.clone())),
            pending: Some(1),
            spare: None,
            stopped: false,
        };
        assert!(state.gate.decide(start).is_ok());
        fps.store(60, Ordering::Release);
        let period = Duration::from_secs(1) / 60;
        assert_eq!(state.gate.remaining(start), period);
        assert_eq!(state.take_due(start + period), Some(1));
        let resume = start + Duration::from_secs(2);
        assert_eq!(state.take_due(resume), None);
        assert!(state.gate.decide(resume).is_ok());
        assert_eq!(state.gate.remaining(resume), period);
        state.pending = Some(2);
        state.stopped = true;
        assert_eq!(state.take_due(resume + period), None);
    }

    #[test]
    fn wgc_frame_rate_gate_throttles_and_adapts_to_fps_increase() {
        let fps = Arc::new(AtomicU32::new(15));
        let mut gate = FrameRateGate::new(Some(Arc::clone(&fps)));
        let t0 = Instant::now();
        assert!(gate.decide(t0).is_ok());
        assert!(gate.decide(t0 + Duration::from_millis(10)).is_err());

        // Raising FPS clamps the pending deadline so frames resume sooner without recreating WGC.
        fps.store(60, Ordering::Release);
        let remaining = gate
            .decide(t0 + Duration::from_millis(12))
            .expect_err("still within 60 Hz interval");
        assert!(remaining <= Duration::from_secs(1) / 60);
        assert!(gate.decide(t0 + Duration::from_millis(30)).is_ok());
    }

    #[test]
    fn wgc_frame_rate_gate_without_limit_allows_all_frames() {
        let mut gate = FrameRateGate::new(None);
        let t0 = Instant::now();
        assert!(gate.decide(t0).is_ok());
        assert!(gate.decide(t0).is_ok());
    }
}
