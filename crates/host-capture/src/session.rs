use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface;

use crate::dxgi::DxgiCapturer;
use crate::error::CaptureError;
use crate::wgc::{OnFrameCallback, TimedFrameCallback, WgcCaptureSession};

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

/// Унифицированная сессия захвата экрана с автоматическим отказоустойчивым переключением (Failover)
/// WGC (основной) -> DXGI Desktop Duplication (резервный)
pub struct ScreenCaptureSession {
    wgc_session: Option<WgcCaptureSession>,
    dxgi_stop: Option<Arc<AtomicBool>>,
    dxgi_thread: Option<std::thread::JoinHandle<()>>,
    pub backend: CaptureBackend,
    pub width: u32,
    pub height: u32,
}

fn dxgi_idle(error: &CaptureError) -> bool {
    matches!(error, CaptureError::Timeout(_))
}

#[test]
fn dxgi_timeout_keeps_source_but_loss_closes_generation() {
    for loss in [
        CaptureError::AccessLost,
        CaptureError::ModeChanged,
        CaptureError::AccessLost,
    ] {
        let mut session = ScreenCaptureSession {
            wgc_session: None,
            dxgi_stop: None,
            dxgi_thread: Some(std::thread::spawn(move || {
                assert!(dxgi_idle(&CaptureError::Timeout(100)));
                assert!(!dxgi_idle(&loss));
            })),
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

impl ScreenCaptureSession {
    /// Получить список всех доступных мониторов (индекс, ширина, высота) с отказоустойчивостью
    pub fn enumerate_monitors() -> Result<Vec<(usize, u32, u32)>, CaptureError> {
        if let Ok(monitors) = WgcCaptureSession::enumerate_monitors() {
            if !monitors.is_empty() {
                return Ok(monitors);
            }
        }

        // Резервное перечисление через DXGI
        let factory: windows::Win32::Graphics::Dxgi::IDXGIFactory1 =
            unsafe { windows::Win32::Graphics::Dxgi::CreateDXGIFactory1()? };
        let mut result = Vec::new();
        let mut adapter_idx = 0;
        let mut global_idx = 0usize;

        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            let mut out_idx = 0;
            while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                if let Ok(desc) = unsafe { output.GetDesc() } {
                    let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left)
                        .unsigned_abs();
                    let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top)
                        .unsigned_abs();
                    result.push((global_idx, w, h));
                    global_idx += 1;
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }

        if result.is_empty() {
            result.push((0, 1920, 1080));
        }
        Ok(result)
    }

    /// Получить виртуальные координаты рабочего стола (origin_x, origin_y, width, height) для монитора
    pub fn monitor_region(monitor_index: usize) -> Option<(i32, i32, u32, u32)> {
        // Приоритет: точные границы выбранного WGC-монитора через GetMonitorInfoW(HMONITOR),
        // чтобы индекс из `enumerate_monitors()` всегда совпадал с координатами SetCursorPos.
        if let Some(region) = WgcCaptureSession::monitor_region(monitor_index) {
            return Some(region);
        }

        // Резервный поиск по DXGI, если EnumDisplayMonitors недоступен
        // SAFETY: CreateDXGIFactory1 и EnumAdapters1/EnumOutputs/GetDesc безопасны при валидных COM-вызовах.
        let factory: windows::Win32::Graphics::Dxgi::IDXGIFactory1 =
            unsafe { windows::Win32::Graphics::Dxgi::CreateDXGIFactory1().ok()? };
        let (adapter_idx, out_idx) = Self::resolve_dxgi_adapter_output(monitor_index);
        let adapter = unsafe { factory.EnumAdapters1(adapter_idx).ok()? };
        let output = unsafe { adapter.EnumOutputs(out_idx).ok()? };
        let desc = unsafe { output.GetDesc().ok()? };
        let rc = desc.DesktopCoordinates;
        let w = (rc.right - rc.left).unsigned_abs();
        let h = (rc.bottom - rc.top).unsigned_abs();
        Some((rc.left, rc.top, w, h))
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
        if force_dxgi {
            let cb_dxgi: TimedFrameCallback = Arc::new(move |tex, dev, w, h, time| {
                cb_arc(tex, dev, w, h, CaptureBackend::Dxgi, time)
            });
            return Self::start_dxgi_monitor_internal(
                monitor_index,
                cb_dxgi,
                dxgi_fps,
                with_cursor,
            );
        }

        // 1. Попытка запуска через основной механизм: Windows Graphics Capture (WGC)
        let cb_wgc = Arc::clone(&cb_arc);
        match WgcCaptureSession::start_timed(
            monitor_index,
            with_cursor,
            Arc::new(move |tex, dev, w, h, time| cb_wgc(tex, dev, w, h, CaptureBackend::Wgc, time)),
        ) {
            Ok(wgc) => {
                let width = wgc.width;
                let height = wgc.height;
                tracing::info!(
                    "Аппаратный захват экрана активен через WGC [монитор #{}, {}x{}]",
                    monitor_index,
                    width,
                    height
                );
                return Ok(Self {
                    wgc_session: Some(wgc),
                    dxgi_stop: None,
                    dxgi_thread: None,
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

        // 2. Резервный запуск через DXGI Desktop Duplication (Failover)
        let cb_dxgi: TimedFrameCallback = Arc::new(move |tex, dev, w, h, time| {
            cb_arc(tex, dev, w, h, CaptureBackend::Dxgi, time)
        });
        Self::start_dxgi_monitor_internal(monitor_index, cb_dxgi, dxgi_fps, with_cursor)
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
        )
    }

    fn start_dxgi_monitor_internal(
        monitor_index: usize,
        callback: TimedFrameCallback,
        fps: Option<Arc<AtomicU32>>,
        with_cursor: bool,
    ) -> Result<Self, CaptureError> {
        let (adapter_idx, output_idx) = Self::resolve_dxgi_adapter_output(monitor_index);
        let capturer = DxgiCapturer::new(adapter_idx, output_idx)?;
        let width = capturer.width;
        let height = capturer.height;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let thread = std::thread::Builder::new()
            .name("dxgi-capture-thread".into())
            .spawn(move || {
                let mut deadline = Instant::now();
                let mut overlay = CursorOverlay::default();
                while !stop_clone.load(Ordering::Relaxed) {
                    // Let duplication accumulate desktop changes while the last frame
                    // is released. Dropping an acquired frame can lose a final update.
                    while Instant::now() < deadline {
                        if stop_clone.load(Ordering::Relaxed) {
                            return;
                        }
                        let wait = deadline.saturating_duration_since(Instant::now());
                        if let Some(rate) = &fps {
                            let latest =
                                Duration::from_secs(1) / rate.load(Ordering::Acquire).max(1);
                            if wait > latest {
                                deadline = Instant::now() + latest;
                            }
                        }
                        std::thread::park_timeout(
                            deadline
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(16)),
                        );
                    }
                    match capturer.acquire_frame(100) {
                        Ok(frame) => {
                            if frame.info.LastPresentTime == 0 && !with_cursor {
                                // Обновление только позиции/формы курсора без нового кадра рабочего стола
                                continue;
                            }
                            if let Some(rate) = &fps {
                                let interval =
                                    Duration::from_secs(1) / rate.load(Ordering::Relaxed).max(1);
                                let now = Instant::now();
                                deadline = if now.duration_since(deadline) >= interval {
                                    now + interval
                                } else {
                                    deadline + interval
                                };
                            }
                            let composited = if with_cursor {
                                overlay.draw(&capturer, &frame).ok().flatten()
                            } else {
                                None
                            };
                            let tex_ptr = composited.as_ref().unwrap_or(&frame.texture).as_raw();
                            let dev_ptr = capturer.device.as_raw();
                            let fw = capturer.width;
                            let fh = capturer.height;
                            if let Err(e) = callback(
                                tex_ptr,
                                dev_ptr,
                                fw,
                                fh,
                                crate::FrameTime::Dxgi(frame.info.LastPresentTime),
                            ) {
                                tracing::trace!("Ошибка в колбэке кадра DXGI: {:?}", e);
                            }
                        }
                        Err(e) if dxgi_idle(&e) => continue,
                        Err(e) => {
                            tracing::warn!(%e,"DXGI capture closed");
                            break;
                        }
                    }
                }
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
            dxgi_thread: Some(thread),
            backend: CaptureBackend::Dxgi,
            width,
            height,
        })
    }

    fn resolve_dxgi_adapter_output(monitor_index: usize) -> (u32, u32) {
        let target_hmonitor = WgcCaptureSession::monitor_hmonitor(monitor_index);

        // SAFETY: CreateDXGIFactory1 и EnumAdapters1/EnumOutputs/GetDesc безопасны при валидных COM-вызовах.
        if let Ok(factory) = unsafe {
            windows::Win32::Graphics::Dxgi::CreateDXGIFactory1::<
                windows::Win32::Graphics::Dxgi::IDXGIFactory1,
            >()
        } {
            let mut adapter_idx = 0u32;
            let mut global_idx = 0usize;
            let mut fallback_pair: Option<(u32, u32)> = None;

            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                let mut out_idx = 0u32;
                while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                    if let Some(hmon) = target_hmonitor {
                        if let Ok(desc) = unsafe { output.GetDesc() } {
                            if desc.Monitor == hmon {
                                return (adapter_idx, out_idx);
                            }
                        }
                    }
                    if fallback_pair.is_none() && global_idx == monitor_index {
                        fallback_pair = Some((adapter_idx, out_idx));
                    }
                    global_idx += 1;
                    out_idx += 1;
                }
                adapter_idx += 1;
            }

            if let Some(pair) = fallback_pair {
                return pair;
            }
        }
        (0, monitor_index as u32)
    }

    /// Проверяет, закрылась ли активная сессия захвата (например, по событию WGC `on_closed`).
    pub fn is_closed(&self) -> bool {
        self.dxgi_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
            || self
                .wgc_session
                .as_ref()
                .is_some_and(WgcCaptureSession::is_closed)
    }

    /// Остановка сессии захвата и освобождение всех системных ресурсов
    pub fn stop(&mut self) {
        if let Some(mut wgc) = self.wgc_session.take() {
            wgc.stop();
        }
        if let Some(stop) = self.dxgi_stop.take() {
            stop.store(true, Ordering::Relaxed);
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

// DXGI only reports a visible pointer when it is separate from the desktop.
// Draw on a private GDI-compatible texture, never on a borrowed duplication surface.
#[derive(Default)]
struct CursorOverlay {
    position: Option<(i32, i32)>,
    texture: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
}
impl CursorOverlay {
    fn draw(
        &mut self,
        c: &DxgiCapturer,
        frame: &crate::dxgi::AcquiredFrame<'_>,
    ) -> windows::core::Result<Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>> {
        use windows::Win32::{
            Graphics::{Direct3D11::*, Dxgi::IDXGISurface1},
            UI::WindowsAndMessaging::*,
        };
        if frame.info.LastMouseUpdateTime != 0 {
            let p = frame.info.PointerPosition;
            self.position = p.Visible.as_bool().then_some((p.Position.x, p.Position.y));
        }
        let Some((x, y)) = self.position else {
            return Ok(None);
        };
        unsafe {
            let mut cursor = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            GetCursorInfo(&mut cursor)?;
            if cursor.flags != CURSOR_SHOWING {
                return Ok(None);
            }
            if self.texture.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                frame.texture.GetDesc(&mut desc);
                desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                desc.MiscFlags = D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32;
                desc.CPUAccessFlags = 0;
                desc.Usage = D3D11_USAGE_DEFAULT;
                c.device
                    .CreateTexture2D(&desc, None, Some(&mut self.texture))?;
            }
            let tex = self.texture.as_ref().unwrap();
            c.context.CopyResource(tex, &frame.texture);
            let surface: IDXGISurface1 = tex.cast()?;
            let dc = surface.GetDC(false)?;
            let result = DrawIconEx(dc, x, y, HICON(cursor.hCursor.0), 0, 0, 0, None, DI_NORMAL);
            surface.ReleaseDC(None)?;
            result?;
            Ok(Some(tex.clone()))
        }
    }
}
