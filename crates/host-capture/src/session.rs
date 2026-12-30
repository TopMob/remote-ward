use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{w, Interface};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_RESOURCE_MISC_GDI_COMPATIBLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGISurface1, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, SetEvent, SetWaitableTimer,
    WaitForMultipleObjects, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HICON,
};

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        lp_event_attributes: *const std::ffi::c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut std::ffi::c_void;

    fn CreateWaitableTimerExW(
        lp_timer_attributes: *const std::ffi::c_void,
        lp_timer_name: *const u16,
        dw_flags: u32,
        dw_desired_access: u32,
    ) -> *mut std::ffi::c_void;
}

use crate::dxgi::{CursorUpdate, CursorUpdateCallback, DxgiCapturer};
use crate::error::CaptureError;
use crate::wgc::{OnFrameCallback, TimedFrameCallback, WgcCaptureSession};
use crate::{
    rect_dimensions, CallbackFailureTracker, LastFrameHeartbeat, MAX_CONSECUTIVE_CALLBACK_ERRORS,
};

const DXGI_ACQUIRE_TIMEOUT_MS: u32 = 20;

/// Активный бэкенд захвата экрана
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    /// Windows Graphics Capture (WinRT COM / Zero-Copy) — основной бэкенд
    Wgc,
    /// DXGI Desktop Duplication — резервный бэкенд при сбое или недоступности WGC
    Dxgi,
}

/// Callback carrying the exact capture backend for each delivered frame so callers
/// never race a separate mutable flag against initial capture callbacks.
///
/// # Safety contract
/// The two raw pointers borrow the capture texture (`ID3D11Texture2D`) and owning device
/// (`ID3D11Device`) only for the duration of the call; callers must not store them past return
/// or take ownership.
pub type OnBackendFrameCallback = Arc<
    dyn Fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            u32,
            u32,
            CaptureBackend,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

/// Callback carrying the capture backend and local frame timestamp for each delivered frame.
///
/// # Safety contract
/// The two raw pointers borrow the capture texture (`ID3D11Texture2D`) and owning device
/// (`ID3D11Device`) only for the duration of the call; callers must not store them past return
/// or take ownership.
pub type TimedBackendCallback = Arc<
    dyn Fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            u32,
            u32,
            CaptureBackend,
            crate::FrameTime,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

struct StopEvent(HANDLE);

// SAFETY: Win32 event handles are kernel objects safe to signal from another thread via `SetEvent`
// and are closed exactly once when the owning `Arc<StopEvent>` drops.
unsafe impl Send for StopEvent {}
// SAFETY: Concurrent `SetEvent` / wait calls on a Win32 event handle are kernel-synchronized.
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn new() -> Option<Self> {
        // SAFETY: Creating an unnamed manual-reset initially non-signaled event with default
        // security attributes passes null pointers for both optional parameters.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        (!raw.is_null()).then_some(Self(HANDLE(raw)))
    }

    fn signal(&self) {
        // SAFETY: `self.0` is an open event handle owned for the lifetime of `self`.
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `CreateEventW` and is closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct HighResTimer(HANDLE);

impl HighResTimer {
    fn new() -> Option<Self> {
        // SAFETY: Default security attributes and null name; try high-resolution first, then fall
        // back to a standard auto-reset waitable timer on older Windows builds.
        let mut raw = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        };
        if raw.is_null() {
            // SAFETY: Same parameters with flags=0 for standard waitable timer fallback.
            raw = unsafe {
                CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS.0)
            };
        }
        (!raw.is_null()).then_some(Self(HANDLE(raw)))
    }

    fn wait(&self, duration: Duration, stop_event: &StopEvent) -> bool {
        let hundred_ns = i64::try_from(duration.as_nanos() / 100)
            .unwrap_or(i64::MAX)
            .max(1);
        let due_time = -hundred_ns;
        // SAFETY: `self.0` is a valid waitable timer handle and `due_time` points to a local `i64`.
        let set_ok = unsafe { SetWaitableTimer(self.0, &due_time, 0, None, None, false) }.is_ok();
        if !set_ok {
            std::thread::park_timeout(duration);
            return false;
        }
        let handles = [stop_event.raw(), self.0];
        // SAFETY: Both handles remain valid for the duration of the wait call.
        let signaled = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
        signaled == WAIT_OBJECT_0
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `CreateWaitableTimerExW` and is closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    fn enter_capture() -> Self {
        let mut task_index = 0u32;
        // SAFETY: `"Capture"` is a valid null-terminated wide string and `task_index` is writable.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task_index) }.ok();
        Self(handle)
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: `handle` was returned by `AvSetMmThreadCharacteristicsW` on this thread.
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(handle);
            }
        }
    }
}

/// Унифицированная сессия захвата экрана с автоматическим отказоустойчивым переключением (Failover)
/// WGC (основной) -> DXGI Desktop Duplication (резервный)
pub struct ScreenCaptureSession {
    wgc_session: Option<WgcCaptureSession>,
    dxgi_stop: Option<Arc<AtomicBool>>,
    dxgi_stop_event: Option<Arc<StopEvent>>,
    dxgi_closed: Arc<AtomicBool>,
    dxgi_heartbeat: Arc<LastFrameHeartbeat>,
    dxgi_thread: Option<std::thread::JoinHandle<()>>,
    separate_cursor: Arc<AtomicBool>,
    cursor_callback: Arc<Mutex<Option<CursorUpdateCallback>>>,
    pub backend: CaptureBackend,
    pub width: u32,
    pub height: u32,
}

fn dxgi_idle(error: &CaptureError) -> bool {
    matches!(error, CaptureError::Timeout(_))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DxgiEmitDecision {
    emit: bool,
    advance_deadline: bool,
}

fn decide_dxgi_emit(
    last_present_time: i64,
    with_cursor: bool,
    pointer_changed: bool,
) -> DxgiEmitDecision {
    if last_present_time != 0 {
        DxgiEmitDecision {
            emit: true,
            advance_deadline: true,
        }
    } else if with_cursor && pointer_changed {
        DxgiEmitDecision {
            emit: true,
            advance_deadline: false,
        }
    } else {
        DxgiEmitDecision {
            emit: false,
            advance_deadline: false,
        }
    }
}

fn advance_deadline(deadline: Instant, now: Instant, interval: Duration) -> Instant {
    if now.saturating_duration_since(deadline) >= interval {
        now + interval
    } else {
        deadline + interval
    }
}

fn handle_dxgi_callback_result(
    res: Result<(), Box<dyn std::error::Error + Send + Sync>>,
    tracker: &mut CallbackFailureTracker,
    heartbeat: &LastFrameHeartbeat,
) -> bool {
    match res {
        Ok(()) => {
            heartbeat.mark();
            tracker.record_ok();
            true
        }
        Err(e) => {
            let (count, should_close) = tracker.record_err();
            if should_close {
                tracing::error!(
                    consecutive_errors = count,
                    error = ?e,
                    "DXGI callback failed repeatedly; closing session"
                );
                false
            } else {
                tracing::trace!("Ошибка в колбэке кадра DXGI ({count}): {:?}", e);
                true
            }
        }
    }
}

impl ScreenCaptureSession {
    /// Получить список всех доступных мониторов (индекс, ширина, высота) с отказоустойчивостью
    pub fn enumerate_monitors() -> Result<Vec<(usize, u32, u32)>, CaptureError> {
        if let Ok(monitors) = WgcCaptureSession::enumerate_monitors() {
            if !monitors.is_empty() {
                return Ok(monitors);
            }
        }

        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut result = Vec::new();
        let mut adapter_idx = 0u32;
        let mut global_idx = 0usize;

        // SAFETY: `factory` is valid for the duration of adapter and output enumeration.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            let mut out_idx = 0u32;
            // SAFETY: `adapter` is valid for output enumeration.
            while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                // SAFETY: `output` is a valid IDXGIOutput COM object.
                if let Ok(desc) = unsafe { output.GetDesc() } {
                    if desc.AttachedToDesktop.as_bool() {
                        if let Some((_, _, w, h)) = rect_dimensions(desc.DesktopCoordinates) {
                            result.push((global_idx, w, h));
                            global_idx += 1;
                        }
                    }
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }

        if result.is_empty() {
            return Err(CaptureError::OutputNotFound(0));
        }
        Ok(result)
    }

    /// Получить виртуальные координаты рабочего стола (origin_x, origin_y, width, height) для монитора
    pub fn monitor_region(monitor_index: usize) -> Option<(i32, i32, u32, u32)> {
        if let Some(region) = WgcCaptureSession::monitor_region(monitor_index) {
            return Some(region);
        }

        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
        let (adapter_idx, out_idx) =
            Self::resolve_dxgi_adapter_output_with_factory(&factory, monitor_index)?;
        // SAFETY: `factory` is valid for adapter lookup.
        let adapter = unsafe { factory.EnumAdapters1(adapter_idx).ok()? };
        // SAFETY: `adapter` is valid for output lookup.
        let output = unsafe { adapter.EnumOutputs(out_idx).ok()? };
        // SAFETY: `output` is a valid IDXGIOutput COM object.
        let desc = unsafe { output.GetDesc().ok()? };
        rect_dimensions(desc.DesktopCoordinates)
    }

    /// Запуск захвата основного дисплея с автоматическим отказоустойчивым переходом на DXGI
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

    /// Запуск захвата указанного монитора с автоматическим отказоустойчивым переходом на DXGI при ошибке WGC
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
        Self::start_with_rate(monitor_index, with_cursor, false, None, Arc::new(callback))
    }

    pub fn start_with_rate(
        monitor_index: usize,
        with_cursor: bool,
        force_dxgi: bool,
        dxgi_fps: Option<Arc<AtomicU32>>,
        cb_arc: OnFrameCallback,
    ) -> Result<Self, CaptureError> {
        let wrapped: OnBackendFrameCallback =
            Arc::new(move |tex, dev, w, h, _backend| cb_arc(tex, dev, w, h));
        Self::start_with_backend_rate(monitor_index, with_cursor, force_dxgi, dxgi_fps, wrapped)
    }

    pub fn start_with_backend_rate(
        monitor_index: usize,
        with_cursor: bool,
        force_dxgi: bool,
        dxgi_fps: Option<Arc<AtomicU32>>,
        cb_arc: OnBackendFrameCallback,
    ) -> Result<Self, CaptureError> {
        Self::start_timed(
            monitor_index,
            with_cursor,
            force_dxgi,
            dxgi_fps,
            Arc::new(move |tex, dev, w, h, backend, _| cb_arc(tex, dev, w, h, backend)),
        )
    }

    pub fn start_timed(
        monitor_index: usize,
        with_cursor: bool,
        force_dxgi: bool,
        dxgi_fps: Option<Arc<AtomicU32>>,
        cb_arc: TimedBackendCallback,
    ) -> Result<Self, CaptureError> {
        Self::start_timed_with_cursor(
            monitor_index,
            with_cursor,
            force_dxgi,
            dxgi_fps,
            cb_arc,
            None,
            None,
        )
    }

    pub fn start_timed_with_cursor(
        monitor_index: usize,
        with_cursor: bool,
        force_dxgi: bool,
        dxgi_fps: Option<Arc<AtomicU32>>,
        cb_arc: TimedBackendCallback,
        separate_cursor: Option<Arc<AtomicBool>>,
        cursor_callback: Option<CursorUpdateCallback>,
    ) -> Result<Self, CaptureError> {
        let separate_flag = separate_cursor.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let cursor_cb_slot = Arc::new(Mutex::new(cursor_callback));
        if force_dxgi {
            let cb_dxgi: TimedFrameCallback = Arc::new(move |tex, dev, w, h, time| {
                cb_arc(tex, dev, w, h, CaptureBackend::Dxgi, time)
            });
            return Self::start_dxgi_monitor_internal(
                monitor_index,
                cb_dxgi,
                dxgi_fps,
                with_cursor,
                separate_flag,
                cursor_cb_slot,
            );
        }

        let cb_wgc = Arc::clone(&cb_arc);
        match WgcCaptureSession::start_timed(
            monitor_index,
            with_cursor,
            dxgi_fps.clone(),
            Arc::new(move |tex, dev, w, h, time| cb_wgc(tex, dev, w, h, CaptureBackend::Wgc, time)),
        ) {
            Ok(wgc) => {
                let width = wgc.width;
                let height = wgc.height;
                let closed = Arc::new(AtomicBool::new(false));
                let heartbeat = Arc::new(LastFrameHeartbeat::new());
                tracing::info!(
                    "Аппаратный захват экрана активен через WGC [монитор #{}, {}x{}]",
                    monitor_index,
                    width,
                    height
                );
                return Ok(Self {
                    wgc_session: Some(wgc),
                    dxgi_stop: None,
                    dxgi_stop_event: None,
                    dxgi_closed: closed,
                    dxgi_heartbeat: heartbeat,
                    dxgi_thread: None,
                    separate_cursor: separate_flag,
                    cursor_callback: cursor_cb_slot,
                    backend: CaptureBackend::Wgc,
                    width,
                    height,
                });
            }
            Err(e) => {
                tracing::warn!(
                    "Не удалось инициализировать захват WGC ({:?}). Активация резервного бэкенда DXGI Desktop Duplication...",
                    e
                );
            }
        }

        let cb_dxgi: TimedFrameCallback = Arc::new(move |tex, dev, w, h, time| {
            cb_arc(tex, dev, w, h, CaptureBackend::Dxgi, time)
        });
        Self::start_dxgi_monitor_internal(
            monitor_index,
            cb_dxgi,
            dxgi_fps,
            with_cursor,
            separate_flag,
            cursor_cb_slot,
        )
    }

    pub fn set_separate_cursor(&self, enabled: bool) {
        self.separate_cursor.store(enabled, Ordering::Release);
    }

    pub fn separate_cursor(&self) -> bool {
        self.separate_cursor.load(Ordering::Acquire)
    }

    pub fn set_cursor_callback(&self, callback: Option<CursorUpdateCallback>) {
        if let Ok(mut slot) = self.cursor_callback.lock() {
            *slot = callback;
        }
    }

    /// Прямой запуск через DXGI Desktop Duplication (для принудительного использования или тестирования резерва)
    pub fn start_dxgi_monitor<F>(monitor_index: usize, callback: F) -> Result<Self, CaptureError>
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
        Self::start_dxgi_monitor_internal(
            monitor_index,
            Arc::new(move |tex, dev, w, h, _| callback(tex, dev, w, h)),
            None,
            true,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
        )
    }

    fn start_dxgi_monitor_internal(
        monitor_index: usize,
        callback: TimedFrameCallback,
        fps: Option<Arc<AtomicU32>>,
        with_cursor: bool,
        separate_cursor: Arc<AtomicBool>,
        cursor_callback: Arc<Mutex<Option<CursorUpdateCallback>>>,
    ) -> Result<Self, CaptureError> {
        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let (adapter_idx, output_idx) =
            Self::resolve_dxgi_adapter_output_with_factory(&factory, monitor_index)
                .ok_or(CaptureError::OutputNotFound(monitor_index as u32))?;
        let mut capturer = DxgiCapturer::new_with_factory(&factory, adapter_idx, output_idx)?;
        let width = capturer.width();
        let height = capturer.height();
        let device = capturer.device().clone();
        let context = capturer.context().clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let stop_event = StopEvent::new().map(Arc::new);
        let stop_event_thread = stop_event.clone();
        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_thread = Arc::clone(&closed_flag);
        let heartbeat = Arc::new(LastFrameHeartbeat::new());
        let heartbeat_thread = Arc::clone(&heartbeat);
        let separate_thread = Arc::clone(&separate_cursor);
        let cursor_cb_thread = Arc::clone(&cursor_callback);

        let thread = std::thread::Builder::new()
            .name("dxgi-capture-thread".into())
            .spawn(move || {
                let _mmcss = MmcssGuard::enter_capture();
                let timer = HighResTimer::new();
                let mut deadline = Instant::now();
                let mut overlay = CursorOverlay::default();
                let mut errors = CallbackFailureTracker::new(MAX_CONSECUTIVE_CALLBACK_ERRORS);

                while !stop_clone.load(Ordering::Acquire) {
                    // Let duplication accumulate desktop changes while the previous frame is
                    // released so a final update is not discarded during pacing.
                    while Instant::now() < deadline {
                        if stop_clone.load(Ordering::Acquire) {
                            closed_thread.store(true, Ordering::Release);
                            return;
                        }
                        let mut wait = deadline.saturating_duration_since(Instant::now());
                        if let Some(rate) = &fps {
                            let latest =
                                Duration::from_secs(1) / rate.load(Ordering::Acquire).max(1);
                            if wait > latest {
                                deadline = Instant::now() + latest;
                                wait = latest;
                            }
                        }
                        let sleep = wait.min(Duration::from_millis(16));
                        if let (Some(t), Some(evt)) = (timer.as_ref(), stop_event_thread.as_ref()) {
                            if t.wait(sleep, evt) {
                                closed_thread.store(true, Ordering::Release);
                                return;
                            }
                        } else {
                            std::thread::park_timeout(sleep);
                        }
                    }

                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }

                    match capturer.acquire_frame(DXGI_ACQUIRE_TIMEOUT_MS) {
                        Ok(frame) => {
                            let is_separate = separate_thread.load(Ordering::Acquire);
                            let pointer_changed = overlay.update_pointer(&frame.info);
                            if is_separate {
                                match overlay.track_separate_cursor(&frame) {
                                    Ok(Some(update)) => {
                                        let cb = cursor_cb_thread
                                            .lock()
                                            .ok()
                                            .and_then(|guard| guard.clone());
                                        if let Some(cb) = cb {
                                            cb(update);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        tracing::warn!(%e, "DXGI pointer shape query closed capture");
                                        break;
                                    }
                                }
                            } else {
                                overlay.reset_separate_cursor();
                            }
                            let bake_cursor = with_cursor && !is_separate;
                            let decision = decide_dxgi_emit(
                                frame.info.LastPresentTime,
                                bake_cursor,
                                pointer_changed,
                            );
                            if !decision.emit {
                                continue;
                            }
                            if decision.advance_deadline {
                                if let Some(rate) = &fps {
                                    let interval = Duration::from_secs(1)
                                        / rate.load(Ordering::Acquire).max(1);
                                    deadline = advance_deadline(deadline, Instant::now(), interval);
                                }
                            }
                            let frame_time = crate::FrameTime::Dxgi(frame.info.LastPresentTime);
                            let composited = if bake_cursor {
                                overlay.draw(&device, &context, &frame).ok().flatten()
                            } else {
                                None
                            };
                            // Release DXGI duplication ownership immediately when rendering from
                            // the private composited texture.
                            let (tex_ptr, _held_frame) = match composited.as_ref() {
                                Some(tex) => {
                                    let ptr = tex.as_raw();
                                    drop(frame);
                                    (ptr, None)
                                }
                                None => (frame.texture().as_raw(), Some(frame)),
                            };
                            let dev_ptr = device.as_raw();
                            let keep_going = handle_dxgi_callback_result(
                                callback(tex_ptr, dev_ptr, width, height, frame_time),
                                &mut errors,
                                &heartbeat_thread,
                            );
                            if !keep_going {
                                break;
                            }
                        }
                        Err(e) if dxgi_idle(&e) => continue,
                        Err(e) => {
                            tracing::warn!(%e, "DXGI capture closed");
                            break;
                        }
                    }
                }
                closed_thread.store(true, Ordering::Release);
            })
            .map_err(|e| {
                CaptureError::InitializationFailed(format!(
                    "Не удалось запустить поток DXGI захвата: {:?}",
                    e
                ))
            })?;

        tracing::info!(
            "Резервный захват DXGI Desktop Duplication успешно запущен [монитор #{}, {}x{}]",
            monitor_index,
            width,
            height
        );

        Ok(Self {
            wgc_session: None,
            dxgi_stop: Some(stop_flag),
            dxgi_stop_event: stop_event,
            dxgi_closed: closed_flag,
            dxgi_heartbeat: heartbeat,
            dxgi_thread: Some(thread),
            separate_cursor,
            cursor_callback,
            backend: CaptureBackend::Dxgi,
            width,
            height,
        })
    }

    fn resolve_dxgi_adapter_output_with_factory(
        factory: &IDXGIFactory1,
        monitor_index: usize,
    ) -> Option<(u32, u32)> {
        let target_hmonitor = WgcCaptureSession::monitor_hmonitor(monitor_index);
        let mut adapter_idx = 0u32;
        let mut global_idx = 0usize;
        let mut fallback_pair: Option<(u32, u32)> = None;

        // SAFETY: `factory` is a valid IDXGIFactory1 COM object.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            let mut out_idx = 0u32;
            // SAFETY: `adapter` is valid for output enumeration.
            while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                // SAFETY: `output` is a valid IDXGIOutput COM object.
                if let Ok(desc) = unsafe { output.GetDesc() } {
                    if let Some(hmon) = target_hmonitor {
                        if desc.Monitor == hmon {
                            return Some((adapter_idx, out_idx));
                        }
                    }
                    if desc.AttachedToDesktop.as_bool()
                        && rect_dimensions(desc.DesktopCoordinates).is_some()
                    {
                        if fallback_pair.is_none() && global_idx == monitor_index {
                            fallback_pair = Some((adapter_idx, out_idx));
                        }
                        global_idx += 1;
                    }
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }

        fallback_pair
    }

    pub fn current_size(&self) -> (u32, u32) {
        if let Some(wgc) = &self.wgc_session {
            wgc.current_size()
        } else {
            (self.width, self.height)
        }
    }

    pub fn time_since_last_frame(&self) -> Option<Duration> {
        if let Some(wgc) = &self.wgc_session {
            wgc.time_since_last_frame()
        } else {
            self.dxgi_heartbeat.elapsed()
        }
    }

    /// Проверяет, закрылась ли активная сессия захвата (например, по событию WGC `on_closed` или после `stop()`).
    pub fn is_closed(&self) -> bool {
        self.dxgi_closed.load(Ordering::Acquire)
            || self
                .dxgi_thread
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            || self
                .wgc_session
                .as_ref()
                .is_some_and(WgcCaptureSession::is_closed)
    }

    /// Остановка сессии захвата и освобождение всех системных ресурсов
    pub fn stop(&mut self) {
        self.dxgi_closed.store(true, Ordering::Release);
        if let Some(mut wgc) = self.wgc_session.take() {
            wgc.stop();
        }
        if let Some(stop) = self.dxgi_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(event) = self.dxgi_stop_event.take() {
            event.signal();
        }
        if let Some(handle) = self.dxgi_thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for ScreenCaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SurfaceDcGuard<'a> {
    surface: &'a IDXGISurface1,
    released: bool,
}

impl<'a> SurfaceDcGuard<'a> {
    fn release(mut self) -> windows::core::Result<()> {
        self.released = true;
        // SAFETY: `self.surface` has an active DC acquired by `GetDC` and is released once here.
        unsafe { self.surface.ReleaseDC(None) }
    }
}

impl Drop for SurfaceDcGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            // SAFETY: `self.surface` still holds an active DC if `release` was not reached.
            unsafe {
                let _ = self.surface.ReleaseDC(None);
            }
        }
    }
}

// DXGI only reports a visible pointer when it is separate from the desktop.
// Draw on a private GDI-compatible texture, never on a borrowed duplication surface.
#[derive(Default)]
struct CursorOverlay {
    position: Option<(i32, i32)>,
    texture: Option<ID3D11Texture2D>,
    texture_spec: Option<(u32, u32, DXGI_FORMAT)>,
    last_pointer: Option<(i32, i32, bool)>,
    emitted_state: Option<(i32, i32, bool)>,
    emitted_shape_id: Option<u64>,
    shape_scratch: Vec<u8>,
}

impl CursorOverlay {
    fn reset_separate_cursor(&mut self) {
        self.last_pointer = None;
        self.emitted_state = None;
        self.emitted_shape_id = None;
        self.shape_scratch.clear();
    }

    fn track_separate_cursor(
        &mut self,
        frame: &crate::dxgi::AcquiredFrame<'_>,
    ) -> Result<Option<CursorUpdate>, CaptureError> {
        if frame.info.LastMouseUpdateTime != 0 {
            let p = frame.info.PointerPosition;
            self.last_pointer = Some((p.Position.x, p.Position.y, p.Visible.as_bool()));
        } else if self.last_pointer.is_none() {
            self.last_pointer = self.position.map(|(x, y)| (x, y, true));
        }

        let shape = match frame.pointer_shape(&mut self.shape_scratch) {
            Ok(Some(captured)) if self.emitted_shape_id != Some(captured.shape_id) => {
                Some(captured)
            }
            Ok(_) => None,
            Err(
                err @ (CaptureError::AccessLost
                | CaptureError::ModeChanged
                | CaptureError::DeviceLost { .. }
                | CaptureError::SessionDisconnected { .. }),
            ) => return Err(err),
            Err(err) => {
                tracing::debug!(%err, "Failed to read DXGI pointer shape");
                None
            }
        };

        if let Some(captured) = shape {
            self.emitted_shape_id = Some(captured.shape_id);
            let (x, y, visible) = self.last_pointer.unwrap_or((0, 0, false));
            self.emitted_state = self.last_pointer;
            return Ok(Some(CursorUpdate {
                shape: Some(captured),
                x,
                y,
                visible,
            }));
        }

        if let Some((x, y, visible)) = self.last_pointer {
            if self.emitted_state != Some((x, y, visible)) {
                self.emitted_state = Some((x, y, visible));
                return Ok(Some(CursorUpdate {
                    shape: None,
                    x,
                    y,
                    visible,
                }));
            }
        }
        Ok(None)
    }

    fn update_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
        if info.LastMouseUpdateTime == 0 {
            return false;
        }
        let p = info.PointerPosition;
        let next = p.Visible.as_bool().then_some((p.Position.x, p.Position.y));
        let changed = next != self.position;
        self.position = next;
        changed
    }

    fn draw(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame: &crate::dxgi::AcquiredFrame<'_>,
    ) -> windows::core::Result<Option<ID3D11Texture2D>> {
        let Some((x, y)) = self.position else {
            return Ok(None);
        };

        let mut cursor = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cursor.cbSize` is set to `size_of::<CURSORINFO>()`.
        unsafe { GetCursorInfo(&mut cursor)? };
        if cursor.flags != CURSOR_SHOWING {
            return Ok(None);
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `frame.texture()` is valid for the duration of `frame` and `desc` is writable.
        unsafe { frame.texture().GetDesc(&mut desc) };
        if desc.Width == 0 || desc.Height == 0 || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Ok(None);
        }

        let spec = (desc.Width, desc.Height, desc.Format);
        if self.texture.is_none() || self.texture_spec != Some(spec) {
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            desc.MiscFlags = D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32;
            desc.CPUAccessFlags = 0;
            desc.Usage = D3D11_USAGE_DEFAULT;
            let mut next_texture = None;
            // SAFETY: `device` is valid and `next_texture` refers to a local writable Option.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut next_texture))? };
            self.texture = next_texture;
            self.texture_spec = Some(spec);
        }

        let Some(tex) = self.texture.as_ref() else {
            return Ok(None);
        };

        // SAFETY: `tex` matches the dimensions and format of `frame.texture()` on the same device.
        unsafe { context.CopyResource(tex, frame.texture()) };
        let surface: IDXGISurface1 = tex.cast()?;
        // SAFETY: `tex` was created with `D3D11_RESOURCE_MISC_GDI_COMPATIBLE` and
        // `DXGI_FORMAT_B8G8R8A8_UNORM`.
        let dc = unsafe { surface.GetDC(false)? };
        let dc_guard = SurfaceDcGuard {
            surface: &surface,
            released: false,
        };
        // SAFETY: `dc` is a valid GDI device context owned by `surface` until `dc_guard` releases it.
        let draw_result =
            unsafe { DrawIconEx(dc, x, y, HICON(cursor.hCursor.0), 0, 0, 0, None, DI_NORMAL) };
        let release_result = dc_guard.release();
        draw_result?;
        release_result?;
        Ok(Some(tex.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_timeout_keeps_source_but_loss_closes_generation() {
        let loss_errors = [
            CaptureError::AccessLost,
            CaptureError::ModeChanged,
            CaptureError::DeviceLost {
                hresult: -2005270523,
            },
            CaptureError::Unsupported {
                hresult: -2005270524,
            },
            CaptureError::PermissionDenied {
                hresult: -2147024891,
            },
            CaptureError::NotCurrentlyAvailable {
                hresult: -2005270494,
            },
            CaptureError::SessionDisconnected {
                hresult: -2005270488,
            },
        ];
        for loss in loss_errors {
            let mut session = ScreenCaptureSession {
                wgc_session: None,
                dxgi_stop: None,
                dxgi_stop_event: None,
                dxgi_closed: Arc::new(AtomicBool::new(false)),
                dxgi_heartbeat: Arc::new(LastFrameHeartbeat::new()),
                dxgi_thread: Some(std::thread::spawn(move || {
                    assert!(dxgi_idle(&CaptureError::Timeout(DXGI_ACQUIRE_TIMEOUT_MS)));
                    assert!(!dxgi_idle(&loss));
                })),
                separate_cursor: Arc::new(AtomicBool::new(false)),
                cursor_callback: Arc::new(Mutex::new(None)),
                backend: CaptureBackend::Dxgi,
                width: 1,
                height: 1,
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            while !session.is_closed() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            session.dxgi_thread.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn dxgi_emit_policy_skips_unchanged_and_does_not_shift_deadline_for_cursor() {
        assert_eq!(
            decide_dxgi_emit(100, false, false),
            DxgiEmitDecision {
                emit: true,
                advance_deadline: true,
            }
        );
        assert_eq!(
            decide_dxgi_emit(0, false, true),
            DxgiEmitDecision {
                emit: false,
                advance_deadline: false,
            }
        );
        assert_eq!(
            decide_dxgi_emit(0, true, false),
            DxgiEmitDecision {
                emit: false,
                advance_deadline: false,
            }
        );
        assert_eq!(
            decide_dxgi_emit(0, true, true),
            DxgiEmitDecision {
                emit: true,
                advance_deadline: false,
            }
        );
    }

    #[test]
    fn cursor_overlay_pointer_tracking_ignores_idle_and_detects_visibility_edges() {
        let mut overlay = CursorOverlay::default();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        assert!(!overlay.update_pointer(&info));

        info.LastMouseUpdateTime = 1;
        info.PointerPosition.Visible = false.into();
        assert!(!overlay.update_pointer(&info));

        info.LastMouseUpdateTime = 2;
        info.PointerPosition.Visible = true.into();
        info.PointerPosition.Position.x = 12;
        info.PointerPosition.Position.y = 34;
        assert!(overlay.update_pointer(&info));

        info.LastMouseUpdateTime = 3;
        assert!(!overlay.update_pointer(&info));

        info.LastMouseUpdateTime = 4;
        info.PointerPosition.Visible = false.into();
        assert!(overlay.update_pointer(&info));
        assert!(!overlay.update_pointer(&info));
    }

    #[test]
    fn dxgi_callback_failures_trip_session_close_and_stop_marks_closed() {
        let mut tracker = CallbackFailureTracker::new(3);
        let heartbeat = LastFrameHeartbeat::new();
        assert!(handle_dxgi_callback_result(
            Err("err1".into()),
            &mut tracker,
            &heartbeat
        ));
        assert!(handle_dxgi_callback_result(
            Ok(()),
            &mut tracker,
            &heartbeat
        ));
        assert!(heartbeat.elapsed().is_some());
        assert!(handle_dxgi_callback_result(
            Err("err2".into()),
            &mut tracker,
            &heartbeat
        ));
        assert!(handle_dxgi_callback_result(
            Err("err3".into()),
            &mut tracker,
            &heartbeat
        ));
        assert!(!handle_dxgi_callback_result(
            Err("err4".into()),
            &mut tracker,
            &heartbeat
        ));

        let mut session = ScreenCaptureSession {
            wgc_session: None,
            dxgi_stop: Some(Arc::new(AtomicBool::new(false))),
            dxgi_stop_event: StopEvent::new().map(Arc::new),
            dxgi_closed: Arc::new(AtomicBool::new(false)),
            dxgi_heartbeat: Arc::new(LastFrameHeartbeat::new()),
            dxgi_thread: None,
            separate_cursor: Arc::new(AtomicBool::new(false)),
            cursor_callback: Arc::new(Mutex::new(None)),
            backend: CaptureBackend::Dxgi,
            width: 1,
            height: 1,
        };
        assert!(!session.is_closed());
        session.stop();
        assert!(session.is_closed());
    }

    #[test]
    fn advance_deadline_keeps_phase_and_resets_after_stall() {
        let t0 = Instant::now();
        let interval = Duration::from_millis(16);
        assert_eq!(
            advance_deadline(t0, t0 + Duration::from_millis(5), interval),
            t0 + interval
        );
        let stalled = t0 + Duration::from_millis(100);
        assert_eq!(advance_deadline(t0, stalled, interval), stalled + interval);
    }

    #[test]
    fn high_res_timer_wakes_immediately_on_stop_event() {
        let timer = HighResTimer::new().expect("waitable timer must be created");
        let stop_event = Arc::new(StopEvent::new().expect("stop event must be created"));
        let signaler = Arc::clone(&stop_event);
        let start = Instant::now();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            signaler.signal();
        });
        assert!(timer.wait(Duration::from_secs(5), &stop_event));
        assert!(start.elapsed() < Duration::from_secs(2));
        handle.join().unwrap();
    }

    #[test]
    fn separate_cursor_controls_suppress_baked_cursor_emits() {
        let session = ScreenCaptureSession {
            wgc_session: None,
            dxgi_stop: None,
            dxgi_stop_event: None,
            dxgi_closed: Arc::new(AtomicBool::new(false)),
            dxgi_heartbeat: Arc::new(LastFrameHeartbeat::new()),
            dxgi_thread: None,
            separate_cursor: Arc::new(AtomicBool::new(false)),
            cursor_callback: Arc::new(Mutex::new(None)),
            backend: CaptureBackend::Dxgi,
            width: 1,
            height: 1,
        };
        assert!(!session.separate_cursor());
        session.set_separate_cursor(true);
        assert!(session.separate_cursor());
        let seen = Arc::new(AtomicBool::new(false));
        let seen_cb = Arc::clone(&seen);
        session.set_cursor_callback(Some(Arc::new(move |_| {
            seen_cb.store(true, Ordering::Release);
        })));
        let cb = session
            .cursor_callback
            .lock()
            .unwrap()
            .clone()
            .expect("callback must be stored");
        cb(CursorUpdate {
            shape: None,
            x: 5,
            y: 6,
            visible: true,
        });
        assert!(seen.load(Ordering::Acquire));

        let with_cursor = true;
        let bake_when_separate = with_cursor && !session.separate_cursor();
        assert!(!bake_when_separate);
        assert_eq!(
            decide_dxgi_emit(0, bake_when_separate, true),
            DxgiEmitDecision {
                emit: false,
                advance_deadline: false,
            }
        );
        session.set_separate_cursor(false);
        assert!(!session.separate_cursor());
        let bake_when_disabled = with_cursor && !session.separate_cursor();
        assert!(bake_when_disabled);
        assert_eq!(
            decide_dxgi_emit(0, bake_when_disabled, true),
            DxgiEmitDecision {
                emit: true,
                advance_deadline: false,
            }
        );
    }
}
