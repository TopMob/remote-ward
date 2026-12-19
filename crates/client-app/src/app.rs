mod handshake;
mod health;
use health::{Heartbeat, Recovery, Status};
#[path = "shortcuts.rs"]
pub(crate) mod shortcuts;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Notify};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton as WinitMouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::windows::WindowAttributesExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window, WindowId};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, HWND_NOTOPMOST,
    HWND_TOP, SWP_FRAMECHANGED, SWP_NOZORDER, SWP_SHOWWINDOW, WS_CAPTION, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

use crate::config::AppConfig;
use crate::decoder::{rank_routes, DecodedFrameOutput, DecoderProbe, MftVideoDecoder};
use crate::launcher::{LauncherAction, LauncherTab, LauncherUI, MicState, PrivacyDisplayState};
use crate::tray::{self, HostStatus, Tray};
use crate::windows_startup::{self, Registration};
use core_protocol::{
    ButtonState, ClientHello, ControlMessage, InputEvent, InputPacket, MouseButton, VideoCodec,
};
use core_transport::FrameReassembler;

#[derive(Default)]
struct HeldMouseButtons(u8);

impl HeldMouseButtons {
    fn forward(
        &mut self,
        tx: &mpsc::UnboundedSender<InputEvent>,
        button: MouseButton,
        state: ButtonState,
    ) {
        let bit = 1u8 << (button as u8);
        let pressed = state == ButtonState::Pressed;
        if (self.0 & bit != 0) == pressed {
            return;
        }
        if tx.send(InputEvent::MouseButton { button, state }).is_ok() {
            self.0 ^= bit;
        }
    }

    fn release(&mut self, tx: &mpsc::UnboundedSender<InputEvent>) {
        // An unmatched right-button up can open the desktop context menu.
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            self.forward(tx, button, ButtonState::Released);
        }
        self.0 = 0;
    }
}

pub enum StreamFrameData {
    Gpu {
        texture: ID3D11Texture2D,
        subresource: u32,
        lease: crate::decoder::SurfaceLease,
        crop: (u32, u32),
    },
    Cpu {
        data: Vec<u8>,
    },
}

pub struct StreamFrame {
    pub width: u32,
    pub height: u32,
    pub latency_us: u64,
    recovery_epoch: u64,
    pub payload: StreamFrameData,
}

#[derive(Default)]
struct VideoMetrics {
    kbps: AtomicU32,
    decode_us: AtomicU32,
    render_us: AtomicU32,
}

#[derive(Default)]
struct ReceiveWindow {
    bytes: u64,
    previous: Option<(u64, Instant)>,
    jitter_us: f64,
}

impl ReceiveWindow {
    fn complete(&mut self, pts: u64, now: Instant, bytes: usize) {
        self.bytes += bytes as u64;
        if let Some((prev, arrival)) = self.previous {
            if pts <= prev {
                return;
            }
            let delta = now.duration_since(arrival).as_micros() as u64;
            let variation = delta.abs_diff(pts - prev);
            self.jitter_us += (variation as f64 - self.jitter_us) / 16.0;
        }
        self.previous = Some((pts, now));
    }

    fn take_kbps(&mut self, elapsed: Duration) -> u32 {
        (std::mem::take(&mut self.bytes) as f64 * 0.008 / elapsed.as_secs_f64()).round() as u32
    }
}

pub struct DecodedFrameQueue {
    proxy: std::sync::OnceLock<Option<EventLoopProxy<tray::Event>>>,
    inner: parking_lot::Mutex<std::collections::VecDeque<StreamFrame>>,
    capacity: usize,
    buf_pool_tx: crossbeam_channel::Sender<Vec<u8>>,
}

impl DecodedFrameQueue {
    fn new(capacity: usize, buf_pool_tx: crossbeam_channel::Sender<Vec<u8>>) -> Self {
        Self {
            proxy: Default::default(),
            inner: parking_lot::Mutex::new(std::collections::VecDeque::with_capacity(capacity)),
            capacity: capacity.max(1),
            buf_pool_tx,
        }
    }

    fn push(&self, frame: StreamFrame) {
        let mut q = self.inner.lock();
        while q.len() >= self.capacity {
            if let Some(evicted) = q.pop_front() {
                if let StreamFrameData::Cpu { data } = evicted.payload {
                    let _ = self.buf_pool_tx.try_send(data);
                }
            }
        }
        let notify = q.is_empty();
        q.push_back(frame);
        drop(q);
        if notify {
            if let Some(Some(p)) = self.proxy.get() {
                let _ = p.send_event(tray::Event::Wake);
            }
        }
    }

    fn drain_into(&self, out: &mut Vec<StreamFrame>) {
        out.clear();
        let mut q = self.inner.lock();
        out.extend(q.drain(..));
    }

    fn clear(&self) {
        let mut q = self.inner.lock();
        for evicted in q.drain(..) {
            if let StreamFrameData::Cpu { data } = evicted.payload {
                let _ = self.buf_pool_tx.try_send(data);
            }
        }
    }
}

#[derive(Default)]
struct DecodeOrder {
    last: Option<u32>,
    pending: Vec<core_transport::ReassembledFrame>,
    gap_since: Option<Instant>,
}

impl DecodeOrder {
    fn expire(&mut self, now: Instant) -> bool {
        if self
            .gap_since
            .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(50))
        {
            *self = Self::default();
            return true;
        }
        false
    }
    fn receive(
        &mut self,
        frame: core_transport::ReassembledFrame,
        now: Instant,
        mut send: impl FnMut(core_transport::ReassembledFrame) -> bool,
    ) -> bool {
        if self
            .last
            .is_some_and(|last| !core_transport::is_newer_frame(frame.frame_id, last))
        {
            return false;
        }
        if frame.is_keyframe {
            self.pending
                .retain(|p| core_transport::is_newer_frame(p.frame_id, frame.frame_id));
            self.last = Some(frame.frame_id.wrapping_sub(1));
        }
        if !self.pending.iter().any(|p| p.frame_id == frame.frame_id) {
            self.pending.push(frame);
        }
        while let Some(last) = self.last {
            let next = last.wrapping_add(1);
            let Some(pos) = self.pending.iter().position(|p| p.frame_id == next) else {
                break;
            };
            if send(self.pending.swap_remove(pos)) {
                *self = Self::default();
                return true;
            }
            self.last = Some(next);
        }
        if self.pending.is_empty() {
            self.gap_since = None;
        } else if self.pending.len() >= 8 {
            *self = Self::default();
            return true;
        } else {
            self.gap_since.get_or_insert(now);
        }
        false
    }
}

struct RawFrameQueue {
    state: parking_lot::Mutex<(std::collections::VecDeque<DecoderInput>, bool)>,
    notify: parking_lot::Condvar,
    capacity: usize,
}

impl RawFrameQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: parking_lot::Mutex::new((
                std::collections::VecDeque::with_capacity(capacity),
                false,
            )),
            notify: parking_lot::Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    /// Push a reassembled frame using drop-oldest semantics.
    /// An incoming keyframe supersedes all older queued frames; P-frame overflow
    /// evicts the oldest queued frame and returns `true` so the receiver requests an IDR.
    fn push(&self, input: DecoderInput) -> bool {
        let mut guard = self.state.lock();
        if guard.1 {
            return false;
        }
        let mut dropped_oldest = false;
        if input.frame.is_keyframe {
            guard.0.clear();
        } else {
            while guard.0.len() >= self.capacity {
                guard.0.pop_front();
                dropped_oldest = true;
            }
        }
        guard.0.push_back(input);
        self.notify.notify_one();
        dropped_oldest
    }

    fn pop_blocking(&self) -> Option<DecoderInput> {
        let mut guard = self.state.lock();
        loop {
            if let Some(item) = guard.0.pop_front() {
                return Some(item);
            }
            if guard.1 {
                return None;
            }
            self.notify.wait(&mut guard);
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock();
        guard.1 = true;
        guard.0.clear();
        self.notify.notify_all();
    }
}

pub struct StreamingSession {
    _timer: core_transport::ScopedTimerPeriod,
    metrics: Arc<VideoMetrics>,
    heartbeat: Arc<parking_lot::Mutex<Heartbeat>>,
    recovery_epoch: Arc<AtomicU64>,
    input_suspended: Arc<AtomicBool>,
    recovery: Recovery,
    next_refresh_request: Instant,
    pub session_id: u64,
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub control_tx: mpsc::UnboundedSender<ControlMessage>,
    pub frame_queue: Arc<DecodedFrameQueue>,
    raw_frame_queue: Arc<RawFrameQueue>,
    pub buf_pool_tx: crossbeam_channel::Sender<Vec<u8>>,
    device_reset_tx: mpsc::UnboundedSender<Arc<DecoderProbe>>,
    initial_probe: std::sync::Weak<DecoderProbe>,
    pub is_running: Arc<AtomicBool>,
    pub cancel_notify: Arc<Notify>,
    pub current_rtt_us: Arc<AtomicU32>,
    pub current_monitor_shared: Arc<AtomicU32>,
    pub display_mode_1to1: (u32, u32, u32),
    pub privacy_display_state: Arc<parking_lot::Mutex<(PrivacyDisplayState, Option<Instant>)>>,
    pub mic_state: Arc<parking_lot::Mutex<(MicState, Option<Instant>)>>,
    pub mic_capture: Arc<parking_lot::Mutex<Option<host_server::WasapiAudioCapture>>>,
    pub disconnect_reason: Arc<parking_lot::Mutex<Option<String>>>,
}

impl StreamingSession {
    fn request_refresh(&self) {
        let _ = self.control_tx.send(ControlMessage::RequestKeyframe {
            session_id: self.session_id,
            reason: core_protocol::KeyframeReason::DecoderReset,
        });
    }

    fn accepts_input(&self) -> bool {
        self.is_running.load(Ordering::Acquire) && self.recovery.status() == Status::Live
    }

    fn reset_decoder(&self, probe: &Arc<DecoderProbe>) {
        let _ = self.device_reset_tx.send(probe.clone());
        let _ = self.control_tx.send(ControlMessage::RequestKeyframe {
            session_id: self.session_id,
            reason: core_protocol::KeyframeReason::DecoderReset,
        });
    }
}

impl StreamingSession {
    fn switch_monitor(&self) {
        let next_idx = self
            .current_monitor_shared
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        self.current_monitor_shared
            .store(next_idx, Ordering::Relaxed);
        let _ = self.control_tx.send(ControlMessage::SwitchMonitor {
            session_id: self.session_id,
            monitor_index: next_idx,
        });
    }

    fn current_privacy_state(&self) -> PrivacyDisplayState {
        let mut guard = self.privacy_display_state.lock();
        if matches!(guard.0, PrivacyDisplayState::Switching) {
            if let Some(since) = guard.1 {
                if since.elapsed() >= Duration::from_secs(8) {
                    guard.0 = PrivacyDisplayState::Error(
                        "Таймаут ответа сервера при переключении мониторов".into(),
                    );
                    guard.1 = None;
                }
            }
        }
        guard.0.clone()
    }

    fn toggle_privacy_display(&self) {
        let mut guard = self.privacy_display_state.lock();
        if matches!(guard.0, PrivacyDisplayState::Switching) {
            return;
        }
        let enable = !matches!(guard.0, PrivacyDisplayState::On);
        guard.0 = PrivacyDisplayState::Switching;
        guard.1 = Some(Instant::now());
        drop(guard);

        let (width, height, refresh_rate) = self.display_mode_1to1;
        let _ = self.control_tx.send(ControlMessage::SetPrivacyDisplay {
            session_id: self.session_id,
            enabled: enable,
            width,
            height,
            refresh_rate,
        });
    }

    fn current_mic_state(&self) -> MicState {
        let mut guard = self.mic_state.lock();
        if matches!(guard.0, MicState::Switching) {
            if let Some(since) = guard.1 {
                if since.elapsed() >= Duration::from_secs(5) {
                    guard.0 =
                        MicState::Error("Таймаут ответа сервера при включении микрофона".into());
                    guard.1 = None;
                }
            }
        }
        if matches!(guard.0, MicState::On)
            && !self.mic_capture.lock().as_ref().is_some_and(|c| c.ready())
        {
            return MicState::Error("Микрофон недоступен. Ожидаем подключения устройства.".into());
        }
        guard.0.clone()
    }

    fn toggle_mic(&self) {
        let mut guard = self.mic_state.lock();
        if matches!(guard.0, MicState::Switching) {
            return;
        }
        let enable = !matches!(guard.0, MicState::On);
        guard.0 = MicState::Switching;
        guard.1 = Some(Instant::now());
        drop(guard);

        if !enable {
            *self.mic_capture.lock() = None;
        }
        let _ = self.control_tx.send(ControlMessage::SetMicEnabled {
            session_id: self.session_id,
            enabled: enable,
        });
    }
}

impl Drop for StreamingSession {
    fn drop(&mut self) {
        *self.mic_capture.lock() = None;
        self.is_running.store(false, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        self.raw_frame_queue.close();
        self.frame_queue.clear();
    }
}

struct EguiDrawData {
    shapes: Vec<egui::epaint::ClippedShape>,
    textures_delta: egui::TexturesDelta,
    pixels_per_point: f32,
}

pub struct HostHandle {
    pub host: Arc<host_server::RemoteWardHost>,
    pub task: tokio::task::JoinHandle<()>,
    error: Arc<parking_lot::Mutex<Option<String>>>,
}

pub struct RemoteWardClientApp {
    pub app_config: AppConfig,
    pub window: Option<Window>,
    pub launcher_ui: LauncherUI,
    pub egui_ctx: egui::Context,
    pub egui_winit_state: Option<egui_winit::State>,
    pub session: Option<StreamingSession>,
    pub session_rx: Option<mpsc::Receiver<Result<StreamingSession, String>>>,
    pub pending_cancel: Option<(Arc<AtomicBool>, Arc<Notify>)>,
    pub connecting_target: Option<String>,
    last_connection_target: Option<String>,
    auto_reconnect: Option<(String, health::AutoReconnect)>,
    closing: bool,
    tray: Option<Tray>,
    tray_proxy: Option<EventLoopProxy<tray::Event>>,
    window_hidden: bool,
    windows_launch: bool,
    last_startup_refresh: Option<Instant>,
    clear_stream_notice: bool,
    pub host_handle: Option<HostHandle>,
    pub renderer: Option<crate::renderer::D3D11Renderer>,
    shortcuts: Option<shortcuts::ShortcutHook>,
    shortcut_retry: Option<Instant>,
    keyboard: Arc<shortcuts::Capture>,
    shortcut_error: Option<String>,
    mouse_captured: bool,
    cursor_in_bar: bool,
    held_mouse: HeldMouseButtons,
    modifiers: winit::keyboard::ModifiersState,
    pub last_monitor_switch: Instant,
    pub last_hud_present: Instant,
    pub last_renderer_retry: Instant,
    pub frames_rendered: u64,
    pub last_stats_instant: Instant,
    pub last_fps: u32,
    pub last_decode_ms: f64,
    pub last_frame_size: (u32, u32),
    pub last_egui_paint_err_log: Option<Instant>,
}

fn launcher_scrolling(input: &egui::InputState) -> bool {
    // Учитываем инерцию egui и последний кадр после применения смещения ScrollArea.
    input.time_since_last_scroll() < 0.05 || input.pointer.is_decidedly_dragging()
}

fn log_egui_paint_error(last_log: &mut Option<Instant>, context: &str, err: &windows::core::Error) {
    if last_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
        tracing::warn!("Ошибка отрисовки egui ({}): {:?}", context, err);
        *last_log = Some(Instant::now());
    } else {
        tracing::debug!("Ошибка отрисовки egui ({}): {:?}", context, err);
    }
}

impl RemoteWardClientApp {
    pub fn new(app_config: AppConfig) -> Self {
        let egui_ctx = egui::Context::default();
        LauncherUI::setup_theme(&egui_ctx);
        let launcher_ui = LauncherUI::new(&app_config);
        let now = Instant::now();

        Self {
            app_config,
            window: None,
            launcher_ui,
            egui_ctx,
            egui_winit_state: None,
            session: None,
            session_rx: None,
            pending_cancel: None,
            connecting_target: None,
            last_connection_target: None,
            auto_reconnect: None,
            closing: false,
            tray: None,
            tray_proxy: None,
            window_hidden: false,
            windows_launch: false,
            last_startup_refresh: None,
            clear_stream_notice: false,
            host_handle: None,
            renderer: None,
            shortcuts: None,
            shortcut_retry: None,
            keyboard: Arc::default(),
            shortcut_error: None,
            mouse_captured: false,
            cursor_in_bar: false,
            held_mouse: HeldMouseButtons::default(),
            modifiers: Default::default(),
            last_monitor_switch: now - Duration::from_secs(1),
            last_hud_present: now - Duration::from_secs(1),
            last_renderer_retry: now - Duration::from_secs(1),
            frames_rendered: 0,
            last_stats_instant: now,
            last_fps: 60,
            last_decode_ms: 0.0,
            last_frame_size: (0, 0),
            last_egui_paint_err_log: None,
        }
    }

    fn get_hwnd(&self) -> Option<HWND> {
        let window = self.window.as_ref()?;
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                return Some(HWND(win32_handle.hwnd.get() as *mut _));
            }
        }
        None
    }

    fn get_letterbox(&self) -> (f64, f64, f64, f64) {
        if let Some(hwnd) = self.get_hwnd() {
            let mut rect = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                let dest_w = (rect.right - rect.left) as f64;
                let dest_h = (rect.bottom - rect.top) as f64;
                let (host_w, host_h) = if self.last_frame_size.0 > 0 && self.last_frame_size.1 > 0 {
                    (self.last_frame_size.0 as f64, self.last_frame_size.1 as f64)
                } else {
                    (2560.0, 1440.0)
                };

                if dest_w > 0.0 && dest_h > 0.0 && host_w > 0.0 && host_h > 0.0 {
                    let scale = (dest_w / host_w).min(dest_h / host_h);
                    let target_w = (host_w * scale).round();
                    let target_h = (host_h * scale).round();
                    let offset_x = ((dest_w - target_w) / 2.0).round();
                    let offset_y = ((dest_h - target_h) / 2.0).round();
                    return (offset_x, offset_y, target_w, target_h);
                }
            }
        }
        (0.0, 0.0, 1920.0, 1080.0)
    }

    pub fn set_fullscreen_mode(&mut self, fullscreen: bool) {
        let window = match self.window.as_ref() {
            Some(w) => w,
            None => return,
        };

        if fullscreen {
            tracing::info!(
                "Переключение окна в честный полноэкранный режим (Borderless Fullscreen)..."
            );
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));

            // Гарантируем через Win32 API, что окно занимает весь физический экран монитора
            if let Some(hwnd) = self.get_hwnd() {
                unsafe {
                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                        let rc = mi.rcMonitor;
                        let w = rc.right - rc.left;
                        let h = rc.bottom - rc.top;

                        let style = GetWindowLongW(hwnd, GWL_STYLE);
                        let clean_style = (style
                            & !(WS_CAPTION.0 as i32
                                | WS_THICKFRAME.0 as i32
                                | WS_MINIMIZEBOX.0 as i32
                                | WS_MAXIMIZEBOX.0 as i32
                                | WS_SYSMENU.0 as i32))
                            | WS_POPUP.0 as i32;
                        SetWindowLongW(hwnd, GWL_STYLE, clean_style);

                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOP,
                            rc.left,
                            rc.top,
                            w,
                            h,
                            SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                        );
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
                        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);

                        let resize_res =
                            self.renderer.as_mut().map(|r| r.resize(w as u32, h as u32));
                        if let Some(Err(e)) = resize_res {
                            let _ = self.handle_renderer_error("fullscreen resize", &e);
                        }
                    }
                }
            }
        } else {
            tracing::info!("Возврат окна в режим компактного лаунчера (1080x700)...");
            window.set_fullscreen(None);

            if let Some(hwnd) = self.get_hwnd() {
                unsafe {
                    let style = GetWindowLongW(hwnd, GWL_STYLE);
                    let windowed_style = (style & !(WS_POPUP.0 as i32))
                        | (WS_OVERLAPPED.0 as i32
                            | WS_CAPTION.0 as i32
                            | WS_SYSMENU.0 as i32
                            | WS_MINIMIZEBOX.0 as i32
                            | WS_THICKFRAME.0 as i32
                            | WS_MAXIMIZEBOX.0 as i32);
                    SetWindowLongW(hwnd, GWL_STYLE, windowed_style);

                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let (x, y) = if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                        let mon_w = mi.rcMonitor.right - mi.rcMonitor.left;
                        let mon_h = mi.rcMonitor.bottom - mi.rcMonitor.top;
                        (
                            mi.rcMonitor.left + (mon_w - 1080) / 2,
                            mi.rcMonitor.top + (mon_h - 700) / 2,
                        )
                    } else {
                        (100, 100)
                    };

                    let _ = SetWindowPos(
                        hwnd,
                        HWND_NOTOPMOST,
                        x,
                        y,
                        1080,
                        700,
                        SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );

                    let resize_res = self.renderer.as_mut().map(|r| r.resize(1080, 700));
                    if let Some(Err(e)) = resize_res {
                        let _ = self.handle_renderer_error("windowed resize", &e);
                    }
                }
            }
        }
    }

    fn shortcut_failure(&mut self, error: String) {
        if self.shortcut_error.as_ref() != Some(&error) {
            tracing::error!("Shortcut capture: {error}");
        }
        self.shortcut_error = Some(error);
        self.shortcut_retry = Some(Instant::now() + Duration::from_secs(2));
    }

    fn maintain_keyboard_worker(&mut self) {
        if self
            .shortcuts
            .as_ref()
            .is_some_and(shortcuts::ShortcutHook::finished)
        {
            if let Some(mut worker) = self.shortcuts.take() {
                let error = worker
                    .stop()
                    .unwrap_or_else(|| "Поток клавиатуры завершён".into());
                self.shortcut_failure(error);
            }
        }
        if self.shortcuts.is_none() && self.shortcut_retry.is_none_or(|t| Instant::now() >= t) {
            if let Some(hwnd) = self.get_hwnd() {
                match shortcuts::ShortcutHook::install(hwnd, self.keyboard.clone()) {
                    Ok(hook) => {
                        self.shortcuts = Some(hook);
                        self.shortcut_retry = None;
                    }
                    Err(e) => self.shortcut_failure(e.to_string()),
                }
            }
        }
    }

    fn sync_stream_input(&mut self) {
        let focused = self.window.as_ref().is_some_and(Window::has_focus);
        if let Some(session) = self
            .session
            .as_ref()
            .filter(|s| focused && !self.launcher_ui.show_overlay && s.accepts_input())
        {
            self.keyboard.resume(&session.input_tx);
            self.set_mouse_capture(self.launcher_ui.relative_mouse);
        } else {
            self.keyboard.pause();
            self.set_mouse_capture(false);
        }
    }

    fn set_mouse_capture(&mut self, capture: bool) {
        if self.mouse_captured == capture {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let mode = if capture {
            winit::window::CursorGrabMode::Confined
        } else {
            winit::window::CursorGrabMode::None
        };
        if let Err(e) = window.set_cursor_grab(mode) {
            tracing::warn!("Cursor grab {mode:?}: {e}");
            if capture {
                self.launcher_ui.relative_mouse = false;
                return;
            }
        }
        window.set_cursor_visible(!capture);
        self.mouse_captured = capture;
    }

    fn release_held_inputs(&mut self) {
        self.keyboard.pause();
        self.set_mouse_capture(false);
        if let Some(ref session) = self.session {
            self.held_mouse.release(&session.input_tx);
        }
    }

    fn reset_egui_after_renderer_recreate(&mut self) {
        let egui_ctx = egui::Context::default();
        LauncherUI::setup_theme(&egui_ctx);
        self.egui_ctx = egui_ctx;
        if let Some(ref window) = self.window {
            self.egui_winit_state = Some(egui_winit::State::new(
                self.egui_ctx.clone(),
                egui::ViewportId::ROOT,
                window,
                Some(window.scale_factor() as f32),
                None,
                None,
            ));
        } else {
            self.egui_winit_state = None;
        }
    }

    fn drop_session_gpu_frames(&mut self) {
        if let Some(ref mut session) = self.session {
            session.frame_queue.clear();
        }
    }

    fn try_recreate_renderer(&mut self, force_now: bool) {
        if self.renderer.is_some() {
            return;
        }
        if !force_now && self.last_renderer_retry.elapsed() < Duration::from_millis(500) {
            return;
        }

        let Some(hwnd) = self.get_hwnd() else {
            return;
        };
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let inner_size = window.inner_size();
        if inner_size.width == 0 || inner_size.height == 0 {
            return;
        }

        self.last_renderer_retry = Instant::now();
        match crate::renderer::D3D11Renderer::new(hwnd, inner_size.width, inner_size.height) {
            Ok(mut new_r) => {
                self.launcher_ui.tearing_supported = new_r.tearing_supported;
                new_r.set_cas_strength(self.app_config.cas_sharpening);
                new_r.set_fastsync_enabled(self.app_config.fastsync_tearing);
                self.probe_decoders(new_r.device());
                self.renderer = Some(new_r);
                self.reset_egui_after_renderer_recreate();
                if let Some(ref session) = self.session {
                    session.reset_decoder(&self.launcher_ui.decoder_probe);
                }
                tracing::info!("D3D11Renderer и egui контекст успешно пересозданы");
            }
            Err(e) => {
                tracing::warn!(
                    "Не удалось пересоздать D3D11Renderer (повтор через 500 мс): {:?}",
                    e
                );
            }
        }
    }

    fn probe_decoders(&mut self, device: &ID3D11Device) {
        let probe = Arc::new(DecoderProbe::new(device.clone()));
        self.launcher_ui.decoder_probe = probe.clone();
        tokio::task::spawn_blocking(move || probe.routes());
    }

    fn handle_renderer_error(&mut self, context: &str, err: &windows::core::Error) -> bool {
        let is_lost = self.renderer.as_ref().is_some_and(|r| r.is_device_lost());
        if is_lost {
            tracing::warn!(
                "Обнаружен сброс GPU устройства (DXGI_ERROR_DEVICE_REMOVED) в {}: {:?}",
                context,
                err
            );
            self.drop_session_gpu_frames();
            self.renderer = None;
            self.launcher_ui.decoder_probe = Arc::default();
            self.try_recreate_renderer(true);
            true
        } else {
            tracing::debug!("Ошибка D3D11 ({}): {:?}", context, err);
            false
        }
    }

    fn paint_egui_and_present(
        &mut self,
        screen_w: u32,
        screen_h: u32,
        draw_data: Option<EguiDrawData>,
        context: &str,
    ) -> bool {
        if let Some(data) = draw_data {
            let clipped = self.egui_ctx.tessellate(data.shapes, data.pixels_per_point);
            let paint_res = if let Some(ref mut d3d11) = self.renderer {
                if let Err(e) = d3d11.update_egui_textures(&data.textures_delta) {
                    tracing::debug!("Ошибка обновления текстур egui ({}): {:?}", context, e);
                }
                d3d11.paint_egui(screen_w, screen_h, data.pixels_per_point, &clipped)
            } else {
                return false;
            };

            if let Err(e) = paint_res {
                if self.handle_renderer_error(context, &e) {
                    return false;
                }
                log_egui_paint_error(&mut self.last_egui_paint_err_log, context, &e);
            }
        }

        let present_res = match self.renderer.as_ref() {
            Some(d3d11) => d3d11.present(),
            None => return false,
        };
        if let Err(e) = present_res {
            let _ = self.handle_renderer_error(context, &e);
            return false;
        }
        true
    }

    fn stream_notice(&self) -> Option<String> {
        if let Some((_, ref ar)) = self.auto_reconnect {
            let attempt = ar.attempt().max(1);
            return Some(format!(
                "Связь потеряна. Переподключение (попытка {attempt}/{})…",
                health::AutoReconnect::MAX_ATTEMPTS
            ));
        }
        match self.session.as_ref()?.recovery.status() {
            Status::Starting => Some("Ожидаем первый кадр…".into()),
            Status::Unreachable => Some("Хост не отвечает. Ожидаем восстановления связи…".into()),
            Status::Refreshing => Some("Связь восстановлена. Ожидаем свежий кадр…".into()),
            Status::Live | Status::Expired => None,
        }
    }

    fn update_stream_health(&mut self) {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| s.is_running.load(Ordering::Acquire))
        else {
            return;
        };
        let now = Instant::now();
        let previous = session.recovery.status();
        let last_pong = session.heartbeat.lock().last_pong();
        let status = session.recovery.tick(now, last_pong);
        if status != previous {
            tracing::info!(
                session_id = session.session_id,
                ?previous,
                ?status,
                "stream health changed"
            );
        }
        let release = status == Status::Unreachable && previous != status;
        if release {
            session.input_suspended.store(true, Ordering::Release);
        }
        if status == Status::Refreshing && previous != status {
            session
                .recovery_epoch
                .store(session.recovery.epoch(), Ordering::Release);
            session.next_refresh_request = now;
        }
        if matches!(status, Status::Starting | Status::Refreshing)
            && now >= session.next_refresh_request
        {
            session.request_refresh();
            session.next_refresh_request = now + health::PING_INTERVAL;
        }
        if status == Status::Expired {
            let error = if now.duration_since(last_pong) >= health::SUSPECT_AFTER {
                "Хост перестал отвечать. Проверьте, включён ли он и доступна ли сеть."
            } else {
                "Хост отвечает, но видео не удалось восстановить."
            };
            self.begin_auto_reconnect(error.into());
        } else if release {
            self.release_held_inputs();
            self.modifiers = Default::default();
        }
    }

    fn build_hud_draw_data(&mut self) -> (LauncherAction, Option<EguiDrawData>) {
        self.launcher_ui.privacy_display_state = self
            .session
            .as_ref()
            .map_or(PrivacyDisplayState::Off, |s| s.current_privacy_state());
        self.launcher_ui.mic_state = self
            .session
            .as_ref()
            .map_or(MicState::Off, |s| s.current_mic_state());
        let notice = self.stream_notice();
        let mut hud_action = LauncherAction::None;
        let mut overlay_draw_data = None;
        let rtt = self.session.as_ref().map_or(0.0, |s| {
            s.current_rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
        });
        let fps = self.last_fps;
        let decode_ms = self.last_decode_ms;
        let bitrate = self.session.as_ref().map_or(0.0, |s| {
            s.metrics.kbps.load(Ordering::Relaxed) as f32 / 1000.0
        });

        if let (Some(ref window), Some(ref mut state)) = (&self.window, &mut self.egui_winit_state)
        {
            let raw_input = state.take_egui_input(window);
            let full_output = self.egui_ctx.run(raw_input, |ctx| {
                hud_action = if let Some(ref notice) = notice {
                    self.launcher_ui.draw_stream_notice(ctx, notice)
                } else {
                    self.launcher_ui
                        .draw_in_stream_hud(ctx, rtt, fps, decode_ms, bitrate)
                };
            });
            state.handle_platform_output(window, full_output.platform_output);
            overlay_draw_data = Some(EguiDrawData {
                shapes: full_output.shapes,
                textures_delta: full_output.textures_delta,
                pixels_per_point: full_output.pixels_per_point,
            });
        }

        (hud_action, overlay_draw_data)
    }

    fn toggle_hud_overlay(&mut self) {
        let opening = !self.launcher_ui.show_overlay;
        self.modifiers = Default::default();
        self.launcher_ui.show_overlay = opening;
        self.sync_stream_input();
        if opening {
            self.release_held_inputs();
            self.last_hud_present = Instant::now() - Duration::from_millis(32);
        }
        if self.launcher_ui.show_overlay {
            tracing::info!("HUD Оверлей ОТКРЫТ: курсор освобожден для UI");
        } else {
            tracing::info!("HUD Оверлей ЗАКРЫТ: курсор возвращен в стрим");
        }
    }

    fn disconnect_to_launcher(&mut self) {
        self.end_session("client_disconnected");
    }

    fn teardown_session_keep_fullscreen(&mut self, reason: &'static str) {
        if let Some((flag, notify)) = self.pending_cancel.take() {
            flag.store(false, Ordering::SeqCst);
            notify.notify_waiters();
        }
        self.release_held_inputs();
        self.modifiers = Default::default();

        if let Some(ref session) = self.session {
            let _ = session.control_tx.send(ControlMessage::Disconnect {
                session_id: session.session_id,
                reason: reason.into(),
            });
            session.is_running.store(false, Ordering::SeqCst);
            session.cancel_notify.notify_waiters();
        }
        self.session = None;
        self.clear_stream_notice = false;
        self.connecting_target = None;
        self.session_rx = None;
        self.launcher_ui.connecting_addr = None;
        self.launcher_ui.show_overlay = false;
        self.launcher_ui.privacy_display_state = PrivacyDisplayState::Off;
        self.launcher_ui.mic_state = MicState::Off;
        if let Some(ref window) = self.window {
            window.set_cursor_visible(true);
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
        }
    }

    fn begin_auto_reconnect(&mut self, fallback_error: String) {
        let Some(target) = self.last_connection_target.clone() else {
            self.failed_session(fallback_error);
            return;
        };
        tracing::info!(%target, "starting bounded fullscreen auto-reconnect");
        self.teardown_session_keep_fullscreen("client_auto_reconnect");
        let now = Instant::now();
        if let Some((_, ar)) = &mut self.auto_reconnect {
            if !ar.on_failure(now, fallback_error.clone()) {
                self.failed_session(fallback_error);
                return;
            }
        } else {
            self.auto_reconnect = Some((target, health::AutoReconnect::new(now)));
        }
        self.last_hud_present = Instant::now() - Duration::from_millis(32);
    }

    fn end_session(&mut self, reason: &'static str) {
        self.auto_reconnect = None;
        self.teardown_session_keep_fullscreen(reason);
        self.launcher_ui.retry_target = None;
        self.last_frame_size = (0, 0);

        self.set_fullscreen_mode(false);

        if let Some(ref window) = self.window {
            window.set_cursor_visible(true);
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
            window.set_title("Remote-Ward");
        }

        tracing::info!("Сеанс стриминга завершен. Окно вернулось в лаунчер Remote-Ward!");
    }

    fn show_launcher(&mut self) {
        if let Some(window) = self.window.as_ref() {
            self.window_hidden = false;
            window.set_visible(true);
            window.set_minimized(false);
            window.focus_window();
            self.last_startup_refresh = None;
        }
    }

    fn tray_failed(&mut self) {
        self.launcher_ui.tray_error =
            Some("Значок в трее недоступен. Окно оставлено открытым.".into());
        self.show_launcher();
    }

    fn hide_launcher(&mut self) {
        if self.session.is_some()
            || self.connecting_target.is_some()
            || self.auto_reconnect.is_some()
            || self.closing
        {
            return;
        }
        if !self.tray.as_mut().is_some_and(Tray::ensure_registered) {
            self.tray_failed();
            return;
        }
        self.launcher_ui.tray_error = None;
        self.release_held_inputs();
        self.shortcuts.take();
        self.shortcut_retry = None;
        if let Some(window) = self.window.as_ref() {
            window.set_visible(false);
            self.window_hidden = true;
        }
    }

    fn refresh_startup(&mut self) {
        self.last_startup_refresh = Some(Instant::now());
        match windows_startup::status() {
            Ok(status) => self.launcher_ui.startup_registration = Some(status),
            Err(error) => {
                self.launcher_ui.startup_registration = None;
                self.launcher_ui.startup_error = Some(error);
            }
        }
    }

    fn request_exit(&mut self, event_loop: &ActiveEventLoop) {
        if self.closing {
            return;
        }
        tracing::info!("Закрытие окна приложения Remote-Ward...");
        self.disconnect_to_launcher();
        self.closing = true;
        if let Some(h) = self.host_handle.as_ref() {
            h.host.stop();
            if let Some(window) = self.window.as_ref() {
                window.set_title("Remote-Ward — остановка хоста…");
            }
        } else {
            event_loop.exit();
        }
    }

    fn toggle_host(&mut self) {
        if self.closing {
            return;
        }
        if let Some(h) = self.host_handle.as_ref() {
            tracing::info!("Остановка встроенного хост-сервера Remote-Ward...");
            h.host.stop();
        } else if self.session.is_none()
            && self.connecting_target.is_none()
            && self.auto_reconnect.is_none()
        {
            tracing::info!("Запуск встроенного хост-сервера Remote-Ward...");
            self.launcher_ui.host_error = None;
            let host_cfg = host_server::HostConfig {
                bitrate_kbps: core_protocol::video_kbps(self.app_config.bitrate_mbps),
                fps: self.app_config.target_fps,
                preferred_codec: self.app_config.preferred_codec,
                monitor_index: self.app_config.selected_monitor,
                clipboard: self.app_config.clipboard,
                auth_token: self.app_config.host_auth_token,
                bind_ip: match self.app_config.bind_address.parse() {
                    Ok(ip) => ip,
                    Err(_) => {
                        self.launcher_ui.host_error = Some("Некорректный адрес привязки".into());
                        return;
                    }
                },
                stun: self.app_config.stun,
                lan_discovery: self.app_config.lan_discovery,
                ..Default::default()
            };
            let host = Arc::new(host_server::RemoteWardHost::new(host_cfg));
            let host_clone = Arc::clone(&host);
            let error = Arc::new(parking_lot::Mutex::new(None));
            let task_error = Arc::clone(&error);
            let proxy = self.tray_proxy.clone();
            let task = tokio::spawn(async move {
                if let Err(e) = host_clone.run().await {
                    tracing::error!(error = %e, "Ошибка работы хост-сервера");
                    *task_error.lock() = Some(format!("Хост не запустился: {e}"));
                }
                if let Some(proxy) = proxy {
                    let _ = proxy.send_event(tray::Event::HostChanged);
                }
            });
            self.host_handle = Some(HostHandle { host, task, error });
        }
        self.update_host_status();
    }

    fn update_host_status(&mut self) {
        if self
            .host_handle
            .as_ref()
            .is_some_and(|h| h.task.is_finished())
        {
            if let Some(h) = self.host_handle.take() {
                if let Some(error) = h.error.lock().take() {
                    self.launcher_ui.host_error = Some(error);
                    if self.window_hidden && !self.closing {
                        self.show_launcher();
                    }
                }
            }
        }
        let status = match self.host_handle.as_ref() {
            None if self.launcher_ui.host_error.is_some() => HostStatus::Error,
            None => HostStatus::Off,
            Some(h) => {
                let state = h.host.state();
                if !state.is_running.load(Ordering::Acquire) {
                    HostStatus::Stopping
                } else if state.client_endpoint.read().is_some() {
                    HostStatus::Connected
                } else if state.capture_primed.load(Ordering::Acquire) {
                    HostStatus::Ready
                } else {
                    HostStatus::Starting
                }
            }
        };
        if let Some(tray) = self.tray.as_mut() {
            tray.set_status(status);
        }
    }

    fn update_host_info(&mut self) {
        if let Some(ref h) = self.host_handle {
            let state = h.host.state();
            let is_running = state.is_running.load(Ordering::Relaxed);
            let client = *state.client_endpoint.read();
            let frames = state.frame_counter.load(Ordering::Relaxed);
            let auth_token = h.host.config().auth_token;
            self.launcher_ui.host_server_info = Some(crate::launcher::HostLiveInfo {
                is_running,
                is_stopping: !is_running,
                is_ready: state.capture_primed.load(Ordering::Acquire),
                client_addr: client,
                frames_streamed: frames,
                auth_token,
            });
        } else {
            self.launcher_ui.host_server_info = None;
        }
    }

    fn failed_session(&mut self, message: String) {
        self.end_session("client_session_lost");
        self.launcher_ui.active_tab = LauncherTab::Connect;
        self.launcher_ui.retry_target = self.last_connection_target.clone();
        self.launcher_ui.error_message = Some(message);
    }

    fn reconnect_manually(&mut self) {
        if let Some((target, mut ar)) = self.auto_reconnect.take() {
            self.teardown_session_keep_fullscreen("client_manual_reconnect");
            ar.trigger_now(Instant::now());
            self.auto_reconnect = Some((target, ar));
            return;
        }
        if self.session.is_some() {
            self.begin_auto_reconnect("Не удалось переподключиться к хосту.".into());
            return;
        }
        let target = self.last_connection_target.clone();
        self.disconnect_to_launcher();
        self.launcher_ui.active_tab = LauncherTab::Connect;
        if let Some(target) = target {
            self.start_connection(target);
        }
    }

    fn start_connection(&mut self, target_endpoint: String) {
        if self.closing
            || self.session.is_some()
            || self.session_rx.is_some()
            || self.connecting_target.is_some()
        {
            tracing::debug!(
                "Игнорируем повторный запрос подключения к {}: подключение уже выполняется или сеанс активен",
                target_endpoint
            );
            return;
        }

        let Some(monitor) = self
            .window
            .as_ref()
            .and_then(|w| w.current_monitor().or_else(|| w.primary_monitor()))
        else {
            self.failed_session("Не удалось определить монитор".into());
            return;
        };
        let size = monitor.size();
        let display = (
            size.width,
            size.height,
            monitor
                .refresh_rate_millihertz()
                .unwrap_or(0)
                .div_ceil(1000),
            monitor.scale_factor() as f32,
        );
        self.connecting_target = Some(target_endpoint.clone());
        self.last_connection_target = Some(target_endpoint.clone());
        self.launcher_ui.retry_target = None;
        self.launcher_ui.error_message = None;

        let (tx, rx) = mpsc::channel(1);
        self.session_rx = Some(rx);

        let is_running = Arc::new(AtomicBool::new(true));
        let cancel_notify = Arc::new(Notify::new());
        self.pending_cancel = Some((Arc::clone(&is_running), Arc::clone(&cancel_notify)));

        let probe = self.launcher_ui.decoder_probe.clone();
        let config_clone = self.app_config.clone();
        let proxy = self.tray_proxy.clone();
        tokio::spawn(async move {
            let res = spawn_streaming_pipeline(
                target_endpoint,
                &config_clone,
                display,
                probe,
                is_running,
                cancel_notify,
                proxy,
            )
            .await;
            let _ = tx.send(res).await;
        });
    }
}

impl ApplicationHandler<tray::Event> for RemoteWardClientApp {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.keyboard.pause();
        self.shortcuts.take();
        self.tray.take();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            // Лаунчер открывается в современном окне 1080x700 с минимальным размером 880x580
            use winit::platform::windows::IconExtWindows;
            let icon = winit::window::Icon::from_resource(1, None)
                .inspect_err(|e| tracing::warn!("Failed to load app icon: {e}"))
                .ok();
            let window_attributes = Window::default_attributes()
                .with_window_icon(icon.clone())
                .with_taskbar_icon(icon)
                .with_title("Remote-Ward")
                .with_class_name(tray::WINDOW_CLASS)
                .with_visible(!self.windows_launch)
                .with_inner_size(winit::dpi::LogicalSize::new(1080.0, 700.0))
                .with_min_inner_size(winit::dpi::LogicalSize::new(880.0, 580.0))
                .with_resizable(true)
                .with_drag_and_drop(false);

            match event_loop.create_window(window_attributes) {
                Ok(window) => {
                    tracing::info!("Окно лаунчера Remote-Ward успешно создано (1080x700)");
                    window.set_cursor_visible(true);
                    let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);

                    if let Ok(handle) = window.window_handle() {
                        if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                            let hwnd = HWND(win32_handle.hwnd.get() as *mut _);

                            let inner_size = window.inner_size();
                            let render_w = if inner_size.width > 0 {
                                inner_size.width
                            } else {
                                1080
                            };
                            let render_h = if inner_size.height > 0 {
                                inner_size.height
                            } else {
                                700
                            };
                            match crate::renderer::D3D11Renderer::new(hwnd, render_w, render_h) {
                                Ok(mut d3d11) => {
                                    tracing::info!("Аппаратный рендерер Direct3D 11 для лаунчера и стрима готов!");
                                    self.launcher_ui.tearing_supported = d3d11.tearing_supported;
                                    d3d11.set_cas_strength(self.app_config.cas_sharpening);
                                    d3d11.set_fastsync_enabled(self.app_config.fastsync_tearing);
                                    self.probe_decoders(d3d11.device());
                                    self.renderer = Some(d3d11);
                                }
                                Err(e) => {
                                    tracing::warn!("Не удалось инициализировать D3D11: {:?}", e);
                                    self.last_renderer_retry = Instant::now();
                                }
                            }
                        }
                    }

                    // Инициализация egui-winit состояния
                    let egui_state = egui_winit::State::new(
                        self.egui_ctx.clone(),
                        egui::ViewportId::ROOT,
                        &window,
                        Some(window.scale_factor() as f32),
                        None,
                        None,
                    );
                    self.egui_winit_state = Some(egui_state);
                    self.window = Some(window);
                    if let (Some(hwnd), Some(proxy)) = (self.get_hwnd(), self.tray_proxy.clone()) {
                        self.tray = Tray::new(hwnd, proxy)
                            .inspect_err(|error| {
                                tracing::warn!(%error, "tray initialization failed");
                            })
                            .ok();
                    }
                    let tray_ready = self.tray.as_mut().is_some_and(Tray::register);
                    let windows_launch = std::mem::take(&mut self.windows_launch);
                    if !tray_ready {
                        self.tray_failed();
                    } else if windows_launch {
                        self.window_hidden = true;
                    }
                    if windows_launch && self.app_config.autostart_host {
                        self.toggle_host();
                    }
                }
                Err(e) => {
                    tracing::error!("Ошибка создания окна приложения: {:?}", e);
                }
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: tray::Event) {
        if self.closing {
            return;
        }
        match event {
            tray::Event::Wake => {}
            tray::Event::Open => self.show_launcher(),
            tray::Event::ExplorerRestarted => {
                if self.tray.as_mut().is_some_and(Tray::register) {
                    self.launcher_ui.tray_error = None;
                } else {
                    self.tray_failed();
                }
            }
            tray::Event::HostChanged => self.update_host_status(),
            tray::Event::Menu => {
                self.update_host_status();
                let action = self.tray.as_ref().and_then(|tray| {
                    tray.menu()
                        .inspect_err(|error| {
                            tracing::warn!(%error, "tray menu failed");
                        })
                        .ok()
                        .flatten()
                });
                match action {
                    Some(tray::MenuAction::Open) => self.show_launcher(),
                    Some(tray::MenuAction::ToggleHost) => self.toggle_host(),
                    Some(tray::MenuAction::Exit) => self.request_exit(event_loop),
                    None => {}
                }
            }
        }
    }

    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if !self.mouse_captured
            || self.launcher_ui.show_overlay
            || !self
                .session
                .as_ref()
                .is_some_and(StreamingSession::accepts_input)
        {
            return;
        }
        if let (Some(session), winit::event::DeviceEvent::MouseMotion { delta: (x, y) }) =
            (&self.session, event)
        {
            let (dx, dy) = (x as i32, y as i32);
            if dx != 0 || dy != 0 {
                let _ = session
                    .input_tx
                    .send(InputEvent::MouseMoveRelative { dx, dy });
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        if matches!(&event, WindowEvent::CloseRequested) {
            if !self.closing
                && self.session.is_none()
                && self.connecting_target.is_none()
                && self.auto_reconnect.is_none()
            {
                self.hide_launcher();
            } else {
                self.request_exit(event_loop);
            }
            return;
        }

        if matches!(
            event,
            WindowEvent::KeyboardInput {
                is_synthetic: true,
                ..
            }
        ) && self.session.is_some()
        {
            return;
        }
        let is_overlay = self.launcher_ui.show_overlay || self.stream_notice().is_some();
        let is_streaming = self
            .session
            .as_ref()
            .is_some_and(StreamingSession::accepts_input)
            && !is_overlay;
        let forward_input = is_streaming && self.window.as_ref().is_some_and(Window::has_focus);

        // #25: Перехватываем Ctrl+Shift+O, Esc (при открытом оверлее) и потерю фокуса ДО egui_winit_state,
        // чтобы виджеты egui не могли поглотить системные хоткеи HUD или оставить залипшие клавиши.
        match &event {
            WindowEvent::ModifiersChanged(mods) => self.modifiers = mods.state(),
            WindowEvent::Focused(true) => self.sync_stream_input(),
            WindowEvent::Focused(false) => {
                self.modifiers = Default::default();
                self.launcher_ui.recording = None;
                self.release_held_inputs();
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if let PhysicalKey::Code(key_code) = key_event.physical_key {
                    let is_pressed = key_event.state == ElementState::Pressed;
                    if is_streaming {
                        if !forward_input || shortcuts::injected_window_input() {
                            return;
                        }
                        self.keyboard
                            .window_key(key_code, is_pressed, key_event.repeat);
                        return;
                    }
                    let binding = crate::config::Binding::new(key_code, self.modifiers);
                    if let Some(action) = self.launcher_ui.recording {
                        use crate::launcher::ShortcutAction;
                        if !is_pressed || key_event.repeat {
                            return;
                        }
                        if key_code == KeyCode::Escape {
                            self.launcher_ui.recording = None;
                            return;
                        }
                        if matches!(
                            key_code,
                            KeyCode::ControlLeft
                                | KeyCode::ControlRight
                                | KeyCode::ShiftLeft
                                | KeyCode::ShiftRight
                                | KeyCode::AltLeft
                                | KeyCode::AltRight
                        ) {
                            return;
                        }
                        if !binding.valid() || self.modifiers.super_key() {
                            self.launcher_ui.binding_error = Some("Выберите другое сочетание");
                            return;
                        }
                        let other = match action {
                            ShortcutAction::Menu => self.app_config.monitor(),
                            ShortcutAction::Monitor => self.app_config.menu(),
                        };
                        if binding == other {
                            self.launcher_ui.binding_error = Some("Сочетание уже занято");
                            return;
                        }
                        match action {
                            ShortcutAction::Menu => self.app_config.menu_binding = Some(binding),
                            ShortcutAction::Monitor => {
                                self.app_config.monitor_binding = Some(binding)
                            }
                        }
                        self.app_config.save();
                        self.launcher_ui.recording = None;
                        return;
                    }
                    if is_overlay
                        && (key_code == KeyCode::Escape || binding == self.app_config.menu())
                        && is_pressed
                        && !key_event.repeat
                        && self
                            .session
                            .as_ref()
                            .is_some_and(StreamingSession::accepts_input)
                    {
                        self.toggle_hud_overlay();
                        return;
                    }
                }
            }
            _ => {}
        }

        // Если активен лаунчер или открыт оверлей, события окна передаются в egui
        if !is_streaming {
            if let Some(ref window) = self.window {
                if let Some(ref mut state) = self.egui_winit_state {
                    let response = state.on_window_event(window, &event);
                    if response.consumed {
                        return;
                    }
                }
            }
        }

        match event {
            WindowEvent::Resized(size) => {
                let resize_res = self
                    .renderer
                    .as_mut()
                    .map(|r| r.resize(size.width, size.height));
                if let Some(Err(e)) = resize_res {
                    let _ = self.handle_renderer_error("WindowEvent::Resized", &e);
                }
            }

            WindowEvent::Focused(_) => {}

            WindowEvent::CursorMoved { position, .. } => {
                if let Some(ref session) = self.session {
                    if forward_input && !self.mouse_captured {
                        let (ox, oy, tw, th) = self.get_letterbox();
                        let pixel = cursor_pixel(
                            (position.x, position.y),
                            (ox, oy, tw, th),
                            self.last_frame_size,
                        );
                        self.cursor_in_bar = pixel.is_none();
                        if let Some((host_x, host_y)) = pixel {
                            let _ = session.input_tx.send(InputEvent::MouseMoveAbsolute {
                                x: host_x,
                                y: host_y,
                            });
                        }
                    }
                }
            }

            WindowEvent::MouseInput {
                state: btn_state,
                button,
                ..
            } => {
                if let Some(ref session) = self.session {
                    if forward_input
                        && (self.mouse_captured
                            || !self.cursor_in_bar
                            || btn_state == ElementState::Released)
                    {
                        let mb = match button {
                            WinitMouseButton::Left => MouseButton::Left,
                            WinitMouseButton::Right => MouseButton::Right,
                            WinitMouseButton::Middle => MouseButton::Middle,
                            WinitMouseButton::Back => MouseButton::X1,
                            WinitMouseButton::Forward => MouseButton::X2,
                            _ => return,
                        };

                        let state = match btn_state {
                            ElementState::Pressed => ButtonState::Pressed,
                            ElementState::Released => ButtonState::Released,
                        };

                        self.held_mouse.forward(&session.input_tx, mb, state);
                    }
                }
            }

            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(ref session) = self.session {
                    if forward_input && (self.mouse_captured || !self.cursor_in_bar) {
                        let (delta_x, delta_y) = match delta {
                            winit::event::MouseScrollDelta::LineDelta(x, y) => {
                                ((x * 120.0) as i16, (y * 120.0) as i16)
                            }
                            winit::event::MouseScrollDelta::PixelDelta(pos) => {
                                (pos.x as i16, pos.y as i16)
                            }
                        };
                        let _ = session
                            .input_tx
                            .send(InputEvent::MouseWheel { delta_y, delta_x });
                    }
                }
            }

            WindowEvent::RedrawRequested => {
                if let Some(ref window) = self.window {
                    window.pre_present_notify();
                }
            }

            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.update_host_status();
        if self.closing {
            if self.host_handle.is_none() {
                event_loop.exit();
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(33),
                ));
            }
            return;
        }
        if self.window_hidden {
            event_loop.set_control_flow(if self.host_handle.is_some() {
                ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(300))
            } else {
                ControlFlow::Wait
            });
            return;
        }
        self.update_stream_health();
        self.maintain_keyboard_worker();
        if self.keyboard.take_monitor()
            && self.last_monitor_switch.elapsed() >= Duration::from_millis(300)
        {
            if let Some(session) = self.session.as_ref().filter(|s| s.accepts_input()) {
                self.last_monitor_switch = Instant::now();
                session.switch_monitor();
            }
        }
        if self.keyboard.hud_requested()
            && !self.launcher_ui.show_overlay
            && self
                .session
                .as_ref()
                .is_some_and(StreamingSession::accepts_input)
        {
            self.toggle_hud_overlay();
        }
        self.sync_stream_input();
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(32),
        ));

        // 1. Автоматическое переподключение в полноэкранном режиме по расписанию backoff
        if self.session.is_none() && self.session_rx.is_none() {
            let next_target = self.auto_reconnect.as_mut().and_then(|(target, ar)| {
                ar.poll_ready(Instant::now())
                    .map(|attempt| (target.clone(), attempt))
            });
            if let Some((target, attempt)) = next_target {
                tracing::info!(attempt, %target, "attempting fullscreen auto-reconnect");
                self.start_connection(target);
            }
        }

        // 2. Проверяем результат асинхронного подключения
        if let Some(ref mut rx) = self.session_rx {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    Some(Err("Фоновая задача подключения завершилась".into()))
                }
                Err(mpsc::error::TryRecvError::Empty) => None,
            };
            if let Some(res) = result {
                self.session_rx = None;
                self.connecting_target = None;
                self.pending_cancel = None;
                match res {
                    Ok(session) => {
                        let was_reconnecting = self.auto_reconnect.is_some();
                        if !was_reconnecting {
                            tracing::info!(
                                "Подключение успешно! Разворачиваем окно в полноэкранный стрим."
                            );
                            self.set_fullscreen_mode(true);
                        } else {
                            tracing::info!("Автопереподключение успешно в полноэкранном режиме.");
                        }

                        if let Some(ref window) = self.window {
                            window.set_cursor_visible(true);
                            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                        }
                        self.keyboard.reset();
                        self.keyboard.configure(&self.app_config);
                        self.frames_rendered = 0;
                        self.last_fps = 0;
                        self.last_stats_instant = Instant::now();
                        // Renderer replacement can race the asynchronous handshake.
                        let current = &self.launcher_ui.decoder_probe;
                        if !session.initial_probe.ptr_eq(&Arc::downgrade(current)) {
                            session.reset_decoder(current);
                        }
                        self.session = Some(session);
                        self.sync_stream_input();
                    }
                    Err(err) => {
                        tracing::warn!("Не удалось подключиться к хосту: {}", err);
                        if let Some((_, ref mut ar)) = self.auto_reconnect {
                            if !ar.on_failure(Instant::now(), err.clone()) {
                                let last = ar.last_error().unwrap_or(&err).to_string();
                                self.failed_session(format!(
                                    "Не удалось переподключиться после {} попыток: {}",
                                    health::AutoReconnect::MAX_ATTEMPTS,
                                    last
                                ));
                            }
                        } else {
                            self.failed_session(format!("Ошибка подключения: {err}"));
                        }
                    }
                }
            }
        }

        // 3. Отрисовка кадров
        let (screen_w, screen_h) = match self.window.as_ref() {
            Some(w) => {
                let sz = w.inner_size();
                (sz.width, sz.height)
            }
            None => return,
        };

        if self
            .session
            .as_ref()
            .is_some_and(|s| !s.is_running.load(Ordering::Acquire))
        {
            let reason = self
                .session
                .as_ref()
                .and_then(|s| s.disconnect_reason.lock().take());
            match reason.as_deref() {
                Some("host_stopped") => self.failed_session("Хост завершил сеанс.".into()),
                Some("session_timeout") => {
                    self.begin_auto_reconnect("Хост закрыл сеанс по тайм-ауту.".into())
                }
                _ => self.failed_session("Хост завершил подключение.".into()),
            }
            return;
        }

        if self.session.is_some() || self.auto_reconnect.is_some() {
            // #28: Повторная инициализация рендерера с кулдауном 500 мс, если устройство было потеряно
            if self.renderer.is_none() {
                self.try_recreate_renderer(false);
            }

            // Режим СТРИМИНГА (или полноэкранного переподключения)
            let mut latest_frame: Option<StreamFrame> = None;
            if let Some(ref mut session) = self.session {
                let mut drained = Vec::new();
                session.frame_queue.drain_into(&mut drained);
                for frame in drained {
                    if session.recovery.status() == Status::Unreachable
                        || frame.recovery_epoch != session.recovery.epoch()
                    {
                        if let StreamFrameData::Cpu { data } = frame.payload {
                            let _ = session.buf_pool_tx.try_send(data);
                        }
                        continue;
                    }
                    // Если в очереди было несколько кадров, возвращаем пропущенные CPU-буферы в пул
                    // (GPU-текстуры освобождаются немедленно при замене Option)
                    if let Some(prev) = latest_frame.replace(frame) {
                        if let StreamFrameData::Cpu { data } = prev.payload {
                            let _ = session.buf_pool_tx.try_send(data);
                        }
                    }
                }
            }

            let handle_hud_action = |app: &mut Self, action: LauncherAction| -> bool {
                match action {
                    LauncherAction::Disconnect => {
                        app.disconnect_to_launcher();
                        true
                    }
                    LauncherAction::Retry => {
                        app.reconnect_manually();
                        true
                    }
                    LauncherAction::SwitchMonitor => {
                        if let Some(session) = &app.session {
                            session.switch_monitor();
                        }
                        false
                    }
                    LauncherAction::TogglePrivacyDisplay => {
                        if let Some(session) = &app.session {
                            session.toggle_privacy_display();
                        }
                        false
                    }
                    LauncherAction::ToggleMic => {
                        if let Some(session) = &app.session {
                            session.toggle_mic();
                        }
                        false
                    }
                    _ => false,
                }
            };

            if let Some(frame) = latest_frame {
                self.last_decode_ms = frame.latency_us as f64 / 1000.0;
                self.last_frame_size = (frame.width, frame.height);

                let overlay_draw_data =
                    if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                        let (hud_action, draw_data) = self.build_hud_draw_data();
                        if handle_hud_action(self, hud_action) {
                            if let StreamFrameData::Cpu { data } = frame.payload {
                                if let Some(ref session) = self.session {
                                    let _ = session.buf_pool_tx.try_send(data);
                                }
                            }
                            return;
                        }
                        draw_data
                    } else {
                        None
                    };

                let cas_strength = self.app_config.cas_sharpening;
                let fastsync_tearing = self.app_config.fastsync_tearing;
                let render_start = Instant::now();
                let mut draw_res: Option<Result<(), windows::core::Error>> = None;

                if let Some(ref mut d3d11) = self.renderer {
                    d3d11.set_cas_strength(cas_strength);
                    d3d11.set_fastsync_enabled(fastsync_tearing);
                    match frame.payload {
                        StreamFrameData::Gpu {
                            texture,
                            subresource,
                            lease,
                            crop,
                        } => {
                            draw_res = Some(d3d11.draw_nv12_texture(
                                &texture,
                                subresource,
                                crop,
                                frame.width,
                                frame.height,
                            ));
                            drop(texture);
                            drop(lease);
                        }
                        StreamFrameData::Cpu { data } => {
                            draw_res = Some(d3d11.draw_nv12(&data, frame.width, frame.height));
                            if let Some(ref session) = self.session {
                                let _ = session.buf_pool_tx.try_send(data);
                            }
                        }
                    }
                } else if let StreamFrameData::Cpu { data } = frame.payload {
                    if let Some(ref session) = self.session {
                        let _ = session.buf_pool_tx.try_send(data);
                    }
                }

                let drew_frame = matches!(draw_res, Some(Ok(())));
                if let Some(Err(e)) = draw_res {
                    if self.handle_renderer_error("video draw", &e) {
                        return;
                    }
                }

                if self.renderer.is_some()
                    && self.paint_egui_and_present(
                        screen_w,
                        screen_h,
                        overlay_draw_data,
                        "HUD over video",
                    )
                {
                    self.last_hud_present = Instant::now();
                    if drew_frame {
                        self.frames_rendered += 1;
                        if let Some(session) = &mut self.session {
                            if !session.recovery.has_presented() {
                                tracing::info!(
                                    session_id = session.session_id,
                                    width = frame.width,
                                    height = frame.height,
                                    "first frame presented"
                                );
                            }
                            let was_live = session.accepts_input();
                            session.recovery.present(frame.recovery_epoch);
                            let live = session.accepts_input();
                            if live {
                                self.auto_reconnect = None;
                            }
                            self.clear_stream_notice = !was_live && live;
                            session.input_suspended.store(!live, Ordering::Release);
                            let render_us =
                                render_start.elapsed().as_micros().min(u32::MAX as u128) as u32;
                            session
                                .metrics
                                .render_us
                                .store(render_us, Ordering::Relaxed);
                            session.metrics.decode_us.store(
                                frame.latency_us.min(u32::MAX as u64) as u32,
                                Ordering::Relaxed,
                            );
                            tracing::trace!(
                                render_us,
                                decode_us = frame.latency_us,
                                "present submitted"
                            );
                        }
                    }
                }
            } else if self.clear_stream_notice
                || ((self.launcher_ui.show_overlay || self.stream_notice().is_some())
                    && self.last_hud_present.elapsed() >= Duration::from_millis(16))
            {
                // #23: Перерисовываем последний видеокадр перед HUD (FLIP_DISCARD) и ограничиваем HUD ~60 Hz
                let (hud_action, overlay_draw_data) =
                    if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                        self.build_hud_draw_data()
                    } else {
                        (LauncherAction::None, None)
                    };
                if handle_hud_action(self, hud_action) {
                    return;
                }

                let redraw_res = self
                    .renderer
                    .as_mut()
                    .map(|d3d11| d3d11.redraw_last_frame());
                if let Some(Err(e)) = redraw_res {
                    if self.handle_renderer_error("HUD redraw_last_frame", &e) {
                        return;
                    }
                }

                if self.renderer.is_some()
                    && self.paint_egui_and_present(
                        screen_w,
                        screen_h,
                        overlay_draw_data,
                        "HUD idle",
                    )
                {
                    self.clear_stream_notice = false;
                    self.last_hud_present = Instant::now();
                }
            }

            // Статистика FPS
            if self.last_stats_instant.elapsed() >= Duration::from_secs(1) {
                self.last_fps = (self.frames_rendered as f64
                    / self.last_stats_instant.elapsed().as_secs_f64())
                .round() as u32;
                self.frames_rendered = 0;
                self.last_stats_instant = Instant::now();
                let rtt_ms = self.session.as_ref().map_or(0.0, |s| {
                    s.current_rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
                });
                if let Some(ref window) = self.window {
                    window.set_title(&format!(
                        "Remote-Ward | {} FPS [FastSync] | RTT: {:.1} мс | Декод: {:.1} мс ({}: меню)",
                        self.last_fps, rtt_ms, self.last_decode_ms,
                        self.app_config.menu().label()
                    ));
                }
            }
        } else {
            // Режим ЛАУНЧЕРА: ограничиваем частоту опроса, чтобы не крутить UI на 1000 FPS в простое
            let idle_wait = if self.connecting_target.is_some() {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(33)
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + idle_wait));

            if self.renderer.is_none() {
                self.try_recreate_renderer(false);
            }

            // Обновляем статус встроенного хост-сервера для отображения в UI
            self.update_host_info();
            if self.launcher_ui.active_tab == LauncherTab::Settings
                && self
                    .last_startup_refresh
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                self.refresh_startup();
            }

            let mut launcher_action = LauncherAction::None;
            let mut launcher_draw_data = None;

            if let (Some(ref window), Some(ref mut state)) =
                (&self.window, &mut self.egui_winit_state)
            {
                if self.launcher_ui.connecting_addr != self.connecting_target {
                    self.launcher_ui.connecting_addr = self.connecting_target.clone();
                }
                let raw_input = state.take_egui_input(window);
                let full_output = self.egui_ctx.run(raw_input, |ctx| {
                    launcher_action = self.launcher_ui.draw_launcher(ctx, &mut self.app_config);
                });
                state.handle_platform_output(window, full_output.platform_output);
                launcher_draw_data = Some(EguiDrawData {
                    shapes: full_output.shapes,
                    textures_delta: full_output.textures_delta,
                    pixels_per_point: full_output.pixels_per_point,
                });
            }

            match launcher_action {
                LauncherAction::Connect(target_endpoint) => {
                    self.start_connection(target_endpoint);
                }
                LauncherAction::Retry => self.reconnect_manually(),
                LauncherAction::ToggleHostServer => self.toggle_host(),
                LauncherAction::Exit => self.request_exit(event_loop),
                LauncherAction::SetWindowsStartup(enabled) => {
                    self.launcher_ui.startup_error = windows_startup::set(enabled).err();
                    self.refresh_startup();
                }
                _ => {}
            }

            if let Some(ref mut d3d11) = self.renderer {
                // В лаунчере кадры синхронизируем с дисплеем. Стрим задаёт свой режим перед кадром.
                d3d11.set_fastsync_enabled(false);
                // Очистка SwapChain глубоким обсидиановым фоном #0c0a14
                d3d11.clear([0.047, 0.039, 0.078, 1.0]);
            }
            if self.paint_egui_and_present(screen_w, screen_h, launcher_draw_data, "launcher")
                && self.egui_ctx.input(launcher_scrolling)
            {
                // Present(1) уже ждёт VSync, дополнительная пауза в 33 мс пропускает кадры.
                event_loop.set_control_flow(ControlFlow::Poll);
            }
        }
    }
}

fn create_mft_decoder(
    width: u32,
    height: u32,
    codec: VideoCodec,
    fps: u32,
    d3d11_device: Option<&ID3D11Device>,
) -> Option<MftVideoDecoder> {
    let res = MftVideoDecoder::new_with_device(width, height, codec, d3d11_device.cloned())
        .or_else(|err| {
            if d3d11_device.is_some() {
                tracing::warn!(
                    "Не удалось инициализировать MFT с D3D11Device ({:?}), переключаемся на CPU...",
                    err
                );
                MftVideoDecoder::new_with_device(width, height, codec, None)
            } else {
                Err(err)
            }
        });
    match res {
        Ok(mut dec) => {
            dec.set_fps(fps);
            Some(dec)
        }
        Err(err) => {
            tracing::warn!("Не удалось инициализировать MftVideoDecoder: {:?}", err);
            None
        }
    }
}

fn dispatch_decoded_output(
    output: DecodedFrameOutput,
    buffer: Vec<u8>,
    frame_queue: &DecodedFrameQueue,
    buf_pool_tx: &crossbeam_channel::Sender<Vec<u8>>,
    recovery_epoch: u64,
) {
    match output {
        DecodedFrameOutput::Gpu {
            texture,
            subresource,
            lease,
            crop,
            width,
            height,
            decode_time_us,
        } => {
            let _ = buf_pool_tx.try_send(buffer);
            frame_queue.push(StreamFrame {
                width,
                height,
                latency_us: decode_time_us,
                recovery_epoch,
                payload: StreamFrameData::Gpu {
                    texture,
                    subresource,
                    lease,
                    crop,
                },
            });
        }
        DecodedFrameOutput::Cpu {
            width,
            height,
            decode_time_us,
        } => {
            frame_queue.push(StreamFrame {
                width,
                height,
                latency_us: decode_time_us,
                recovery_epoch,
                payload: StreamFrameData::Cpu { data: buffer },
            });
        }
    }
}

fn send_pending_nacks(
    reassembler: &FrameReassembler,
    session_id: u64,
    current_frame_id: Option<u32>,
    nack_scratch: &mut Vec<(u32, Vec<u16>)>,
    last_nack_instant: &mut Instant,
    nack_sent_window: &mut u32,
    control_cmd_tx: &mpsc::UnboundedSender<ControlMessage>,
) {
    if last_nack_instant.elapsed() < Duration::from_millis(5) {
        return;
    }

    reassembler.collect_pending_nacks(Duration::from_millis(5), current_frame_id, 32, nack_scratch);
    if nack_scratch.is_empty() {
        return;
    }

    for (fid, missing) in nack_scratch.drain(..) {
        if !missing.is_empty() {
            *nack_sent_window = nack_sent_window.saturating_add(missing.len() as u32);
            let _ = control_cmd_tx.send(ControlMessage::Nack {
                session_id,
                frame_id: fid,
                missing_packet_indices: missing,
            });
        }
    }
    *last_nack_instant = Instant::now();
}

fn cursor_pixel(
    (x, y): (f64, f64),
    (ox, oy, w, h): (f64, f64, f64, f64),
    (fw, fh): (u32, u32),
) -> Option<(u32, u32)> {
    let axis = |v: f64, origin: f64, extent: f64, pixels: u32| {
        let local = v - origin;
        if pixels == 0 || extent < 1. || !(0.0..extent).contains(&local) {
            return None;
        }
        Some(((local / (extent - 1.).max(1.)).min(1.) * (pixels - 1) as f64).round() as u32)
    };
    Some((axis(x, ox, w, fw)?, axis(y, oy, h, fh)?))
}

fn validate_reply(
    reply: &core_protocol::ServerHello,
    offered: &[VideoCodec],
    fps: u32,
) -> Result<(), String> {
    if reply.protocol_version != u32::from(core_protocol::PROTOCOL_VERSION) {
        return Err("Несовместимая версия хоста".into());
    }
    if !offered.contains(&reply.selected_codec) {
        return Err("Хост выбрал недоступный декодер".into());
    }
    if reply.session_id == 0
        || !core_protocol::valid_stream_size(reply.width, reply.height)
        || reply.target_fps != fps
        || !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&reply.target_fps)
    {
        return Err("Хост вернул некорректные параметры видео".into());
    }
    Ok(())
}

struct DecoderInput {
    frame: core_transport::ReassembledFrame,
    recovery_epoch: u64,
}

struct DecoderChannels {
    frame_queue: Arc<DecodedFrameQueue>,
    raw_frame_queue: Arc<RawFrameQueue>,
    device_reset_tx: mpsc::UnboundedSender<Arc<DecoderProbe>>,
    monitor_resize_tx: mpsc::UnboundedSender<(u32, u32)>,
    buf_pool_tx_session: crossbeam_channel::Sender<Vec<u8>>,
}

fn start_decoder(
    reply: &core_protocol::ServerHello,
    d3d11_device: Option<ID3D11Device>,
    probe: Arc<DecoderProbe>,
    is_running_dec: Arc<AtomicBool>,
    control_cmd_tx_dec: mpsc::UnboundedSender<ControlMessage>,
) -> Result<(DecoderChannels, tokio::sync::oneshot::Receiver<bool>), String> {
    let session_id = reply.session_id;
    let negotiated_codec = reply.selected_codec;
    let negotiated_fps = reply.target_fps;
    let (initial_width, initial_height) = (reply.width, reply.height);
    let (device_reset_tx, mut device_reset_rx) = mpsc::unbounded_channel::<Arc<DecoderProbe>>();
    let (monitor_resize_tx, mut monitor_resize_rx) = mpsc::unbounded_channel::<(u32, u32)>();
    // Пул буферов кадров (Zero-Allocation Buffer Pool) с предварительным выделением
    let (buf_pool_tx, buf_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(8);
    let initial_prealloc_size = (initial_width as usize)
        .saturating_mul(initial_height as usize)
        .saturating_mul(3)
        / 2;
    for _ in 0..4 {
        let _ = buf_pool_tx.try_send(Vec::with_capacity(initial_prealloc_size));
    }
    let buf_pool_tx_session = buf_pool_tx.clone();
    let frame_queue = Arc::new(DecodedFrameQueue::new(2, buf_pool_tx.clone()));
    let frame_queue_dec = Arc::clone(&frame_queue);
    let raw_frame_queue = Arc::new(RawFrameQueue::new(4));
    let raw_frame_queue_dec = Arc::clone(&raw_frame_queue);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    std::thread::Builder::new()
        .name("video-decoder".into())
        .spawn(move || {
            let mut active_width = initial_width;
            let mut active_height = initial_height;
            let mut prealloc_size = initial_prealloc_size;
            let mut active_d3d11_device = d3d11_device;
            let mut decoder_opt = create_mft_decoder(
                active_width,
                active_height,
                negotiated_codec,
                negotiated_fps,
                active_d3d11_device.as_ref(),
            );

            if decoder_opt.is_none(){
                probe.invalidate();
            }
            drop(probe);
            if ready_tx.send(decoder_opt.is_some()).is_err() || decoder_opt.is_none() {
                return;
            }
            let mut last_decode_warn = Instant::now() - Duration::from_secs(5);
            let mut suppressed_decode_warns = 0u32;
            const DECODER_RESET_COOLDOWN: Duration = Duration::from_millis(400);
            let mut last_decoder_idr_request = Instant::now() - DECODER_RESET_COOLDOWN;

            let mut active_epoch = 0;
            while is_running_dec.load(Ordering::Acquire) {
                match raw_frame_queue_dec.pop_blocking() {
                    Some(DecoderInput { frame: assembled_frame, recovery_epoch }) => {
                        if assembled_frame.session_id != session_id {
                            continue;
                        }
                        if let Ok(mut probe) = device_reset_rx.try_recv() {
                            while let Ok(next) = device_reset_rx.try_recv() {
                                probe = next;
                            }
                            decoder_opt = None;
                            active_d3d11_device = probe.routes().into_iter()
                                .find(|r| r.codec == negotiated_codec)
                                .and_then(|route|probe.device_for(route));
                        }

                        if active_epoch != recovery_epoch {
                            active_epoch = recovery_epoch;
                            if let Some(ref mut decoder) = decoder_opt {
                                decoder.flush();
                            }
                        }
                        let mut monitor_switched = false;
                        while let Ok((new_w, new_h)) = monitor_resize_rx.try_recv() {
                            if new_w > 0 && new_h > 0 {
                                active_width = new_w;
                                active_height = new_h;
                                prealloc_size = (active_width as usize)
                                    .saturating_mul(active_height as usize)
                                    .saturating_mul(3)
                                    / 2;
                                monitor_switched = true;
                            }
                        }
                        if monitor_switched {
                            if let Some(ref mut decoder) = decoder_opt {
                                decoder.flush();
                            }
                            tracing::info!(
                                "Переключение монитора подтверждено: ожидаемый размер кадра декодера {}x{}",
                                active_width,
                                active_height
                            );
                        }

                        let mut buffer = buf_pool_rx
                            .try_recv()
                            .unwrap_or_else(|_| Vec::with_capacity(prealloc_size));

                        if let Some(ref mut decoder) = decoder_opt {
                            match decoder.decode_into_output(&assembled_frame.data, &mut buffer) {
                                Ok(Some(output)) => {
                                    dispatch_decoded_output(
                                        output,
                                        buffer,
                                        &frame_queue_dec,
                                        &buf_pool_tx,
                                        recovery_epoch,
                                    );
                                }
                                Ok(None) => {
                                    let _ = buf_pool_tx.try_send(buffer);
                                }
                                Err(e) => {
                                    if last_decode_warn.elapsed() >= Duration::from_secs(1) {
                                        if suppressed_decode_warns > 0 {
                                            tracing::warn!(
                                                "Ошибка декодера (пропущено ещё {} похожих): {:?}",
                                                suppressed_decode_warns,
                                                e
                                            );
                                            suppressed_decode_warns = 0;
                                        } else {
                                            tracing::warn!("Ошибка декодера: {:?}", e);
                                        }
                                        last_decode_warn = Instant::now();
                                    } else {
                                        suppressed_decode_warns =
                                            suppressed_decode_warns.saturating_add(1);
                                    }
                                    if assembled_frame.is_keyframe {
                                        decoder_opt = None;
                                        if let Some(mut new_dec) = create_mft_decoder(
                                            active_width,
                                            active_height,
                                            negotiated_codec,
                                            negotiated_fps,
                                            active_d3d11_device.as_ref(),
                                        ) {
                                            if let Ok(Some(output)) = new_dec.decode_into_output(
                                                &assembled_frame.data,
                                                &mut buffer,
                                            ) {
                                                dispatch_decoded_output(
                                                    output,
                                                    buffer,
                                                    &frame_queue_dec,
                                                    &buf_pool_tx,
                                                    recovery_epoch,
                                                );
                                            } else {
                                                let _ = buf_pool_tx.try_send(buffer);
                                            }
                                            decoder_opt = Some(new_dec);
                                        } else {
                                            let _ = buf_pool_tx.try_send(buffer);
                                        }
                                    } else {
                                        if last_decoder_idr_request.elapsed()
                                            >= DECODER_RESET_COOLDOWN
                                        {
                                            let _ = control_cmd_tx_dec.send(
                                                ControlMessage::RequestKeyframe {
                                                    session_id,
                                                    reason:
                                                        core_protocol::KeyframeReason::DecoderReset,
                                                },
                                            );
                                            last_decoder_idr_request = Instant::now();
                                        }
                                        let _ = buf_pool_tx.try_send(buffer);
                                    }
                                }
                            }
                        } else if assembled_frame.is_keyframe {
                            if let Some(mut new_dec) = create_mft_decoder(
                                active_width,
                                active_height,
                                negotiated_codec,
                                negotiated_fps,
                                active_d3d11_device.as_ref(),
                            ) {
                                if let Ok(Some(output)) =
                                    new_dec.decode_into_output(&assembled_frame.data, &mut buffer)
                                {
                                    dispatch_decoded_output(
                                        output,
                                        buffer,
                                        &frame_queue_dec,
                                        &buf_pool_tx,
                                        recovery_epoch,
                                    );
                                } else {
                                    let _ = buf_pool_tx.try_send(buffer);
                                }
                                decoder_opt = Some(new_dec);
                            } else {
                                let _ = buf_pool_tx.try_send(buffer);
                            }
                        } else {
                            if last_decoder_idr_request.elapsed() >= DECODER_RESET_COOLDOWN {
                                let _ = control_cmd_tx_dec.send(ControlMessage::RequestKeyframe {
                                    session_id,
                                    reason: core_protocol::KeyframeReason::DecoderReset,
                                });
                                last_decoder_idr_request = Instant::now();
                            }
                            let _ = buf_pool_tx.try_send(buffer);
                        }
                    }
                    None => break,
                }
            }
        })
        .map_err(|e| format!("Не удалось запустить поток декодера: {e}"))?;
    Ok((
        DecoderChannels {
            frame_queue,
            raw_frame_queue,
            device_reset_tx,
            monitor_resize_tx,
            buf_pool_tx_session,
        },
        ready_rx,
    ))
}

async fn spawn_streaming_pipeline(
    host_endpoint: String,
    config: &AppConfig,
    display: (u32, u32, u32, f32),
    probe: Arc<DecoderProbe>,
    is_running: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    proxy: Option<EventLoopProxy<tray::Event>>,
) -> Result<StreamingSession, String> {
    let host_video_port = 48000u16;
    let metrics = Arc::new(VideoMetrics::default());
    let rx_metrics = Arc::clone(&metrics);
    let current_rtt_us = Arc::new(AtomicU32::new(0));

    // 0. Асинхронное разрешение имени хоста или IP-адреса без блокировки UI-потока
    let resolved_addrs: Vec<SocketAddr> = tokio::select! {
        _ = cancel_notify.notified() => {
            is_running.store(false, Ordering::SeqCst);
            return Err("Подключение отменено".to_string());
        }
        res = tokio::net::lookup_host(&host_endpoint) => {
            res.map_err(|e| format!("Не удалось разрешить адрес '{}': {}", host_endpoint, e))?
                .collect()
        }
    };
    let host_ctrl_addr = resolved_addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| resolved_addrs.into_iter().next())
        .ok_or_else(|| format!("Адрес '{}' не разрешился ни в один IP", host_endpoint))?;

    let bind_addr = if host_ctrl_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };

    // 1. Создаем сокет управления на динамическом свободном порту (с учётом IPv4/IPv6 семейства)
    let control_socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| format!("Не удалось создать сокет управления: {:?}", e))?;
    let control_socket = Arc::new(control_socket);
    core_transport::optimize_udp_socket(&control_socket);

    // 2. Создаем видеосокет на динамическом свободном порту с буфером 8 МБ
    let video_socket_std = std::net::UdpSocket::bind(bind_addr)
        .map_err(|e| format!("Не удалось открыть локальный видеосокет: {:?}", e))?;
    let local_video_port = video_socket_std
        .local_addr()
        .map_err(|e| format!("Ошибка определения локального видеопорта: {:?}", e))?
        .port();

    core_transport::optimize_std_udp_socket(&video_socket_std);
    {
        let sock_ref = socket2::SockRef::from(&video_socket_std);
        let _ = sock_ref.set_recv_buffer_size(8 * 1024 * 1024);
    }
    // 5 мс read_timeout позволяет вовремя опрашивать collect_pending_nacks даже при потере хвоста кадра
    let _ = video_socket_std.set_read_timeout(Some(Duration::from_millis(5)));
    let token = config
        .client_tokens
        .get(&host_endpoint)
        .copied()
        .ok_or("Укажите токен этого хоста")?;
    let control_socket = Arc::new(tokio::select! {
        _=cancel_notify.notified()=>return Err("Отменено".into()),
        r=core_transport::secure::Control::connect(control_socket,host_ctrl_addr,token)=>r.map_err(|e|format!("Не удалось установить защищённое соединение. Проверьте адрес, токен и версию хоста ({e})"))?,
    });
    let video_socket = control_socket.media(video_socket_std);

    // 3. Отправляем ClientHello с динамическим портом local_video_port и ожидаем ServerHello
    let target_bitrate = core_protocol::video_kbps(config.bitrate_mbps);
    let target_fps = config.target_fps;

    let probe_task = probe.clone();
    let mut routes = tokio::select! {
        _ = cancel_notify.notified() => return Err("Подключение отменено".into()),
        result = tokio::task::spawn_blocking(move || probe_task.routes()) => result.map_err(|e|e.to_string())?,
    };
    let preference = (!config.auto_codec).then_some(config.preferred_codec);
    rank_routes(&mut routes, preference, target_fps);
    tracing::debug!(?routes, ?preference, target_fps, "ranked decoder paths");
    let offered: Vec<_> = routes.iter().map(|route| route.codec).collect();
    let offer = ClientHello {
        client_name: "remote-ward-client".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: core_protocol::PROTOCOL_VERSION as u32,
        client_token: token,
        supported_codecs: offered,
        preferred_codec: None,
        screen_width: display.0,
        screen_height: display.1,
        target_fps,
        display_refresh_rate: display.2,
        supports_tearing: config.fastsync_tearing,
        dpi_scale: display.3,
        video_port: local_video_port,
        supports_nack: true,
    };
    let (control_cmd_tx, mut control_cmd_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let handshake = handshake::Handshake {
        socket: control_socket.as_ref(),
        host: host_ctrl_addr,
        running: &is_running,
        cancel: &cancel_notify,
        rate: target_bitrate,
        size: config.stream_size,
    };
    let (server_hello, channels) = handshake
        .negotiate(offer, |reply| {
            let route = routes
                .iter()
                .copied()
                .find(|r| r.codec == reply.selected_codec)
                .ok_or("Нет проверенного декодера")?;
            tracing::info!(?route, "preparing client decoder");
            start_decoder(
                reply,
                probe.device_for(route),
                probe.clone(),
                is_running.clone(),
                control_cmd_tx.clone(),
            )
        })
        .await?;
    let DecoderChannels {
        frame_queue,
        raw_frame_queue,
        device_reset_tx,
        monitor_resize_tx,
        buf_pool_tx_session,
    } = channels;
    let _ = frame_queue.proxy.set(proxy);
    let session_id = server_hello.session_id;
    tracing::info!(session_id,codec=?server_hello.selected_codec,width=server_hello.width,height=server_hello.height,fps=server_hello.target_fps,"decoder ready");
    let host_video_addr = SocketAddr::new(host_ctrl_addr.ip(), host_video_port);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();
    let current_monitor_shared = Arc::new(AtomicU32::new(0));
    let current_monitor_shared_ctrl = Arc::clone(&current_monitor_shared);
    let privacy_display_state = Arc::new(parking_lot::Mutex::new((
        PrivacyDisplayState::Off,
        None::<Instant>,
    )));
    let privacy_display_ctrl = Arc::clone(&privacy_display_state);
    let mic_state = Arc::new(parking_lot::Mutex::new((MicState::Off, None::<Instant>)));
    let mic_state_ctrl = Arc::clone(&mic_state);
    let mic_capture: Arc<parking_lot::Mutex<Option<host_server::WasapiAudioCapture>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let mic_capture_ctrl = Arc::clone(&mic_capture);
    let mic_video_socket = Arc::clone(&video_socket);
    let now = Instant::now();
    let heartbeat = Arc::new(parking_lot::Mutex::new(Heartbeat::new(now)));
    let heartbeat_rx = Arc::clone(&heartbeat);
    let recovery_epoch = Arc::new(AtomicU64::new(0));
    let input_suspended = Arc::new(AtomicBool::new(true));
    let input_suspended_ctrl = Arc::clone(&input_suspended);
    let disconnect_reason = Arc::new(parking_lot::Mutex::new(None::<String>));
    let disconnect_reason_ctrl = Arc::clone(&disconnect_reason);

    // 6. Фоновый прием Pong, SwitchMonitorAck (с проверкой src и session_id)
    let is_running_ctrl_rx = Arc::clone(&is_running);
    let cancel_ctrl_rx = Arc::clone(&cancel_notify);
    let ctrl_socket_rx = Arc::clone(&control_socket);
    let size_limit = config.stream_size;
    let share = config.clipboard;
    let current_rtt_rx = Arc::clone(&current_rtt_us);
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let clip = share.then(host_server::clipboard::SharedExchange::default);
        let mut poll = tokio::time::interval(Duration::from_millis(120));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let stopped = cancel_ctrl_rx.notified();
            if !is_running_ctrl_rx.load(Ordering::Acquire) {
                break;
            }
            let recv_res = tokio::select! {
                _ = stopped => break,
                _ = poll.tick(), if share => {
                    if input_suspended_ctrl.load(Ordering::Acquire) {
                        continue;
                    }
                    if let Some(exchange) = clip.as_ref() {
                        if let Ok(bytes) = exchange.packet(session_id).await.to_packet() {
                            let _ = ctrl_socket_rx.send_to(&bytes, host_ctrl_addr).await;
                        }
                    }
                    continue;
                }
                res = ctrl_socket_rx.recv_from(&mut buf) => res,
            };
            match recv_res {
                Ok((len, src)) => {
                    if src != host_ctrl_addr {
                        continue;
                    }
                    if let Ok(msg) = ControlMessage::from_packet(&buf[..len]) {
                        if msg.session_id() != Some(session_id) {
                            continue;
                        }
                        match msg {
                            ControlMessage::Clipboard {
                                serial, ack, text, ..
                            } if !input_suspended_ctrl.load(Ordering::Acquire) => {
                                if let Some(exchange) = clip.as_ref() {
                                    exchange.receive(serial, ack, text).await;
                                }
                            }
                            ControlMessage::SwitchMonitorAck {
                                monitor_index,
                                width,
                                height,
                                ..
                            } => {
                                current_monitor_shared_ctrl.store(monitor_index, Ordering::Relaxed);
                                if core_protocol::valid_stream_size(width, height)
                                    && size_limit.fit((width, height)) == (width, height)
                                {
                                    let _ = monitor_resize_tx.send((width, height));
                                }
                            }
                            ControlMessage::PrivacyDisplayAck {
                                enabled,
                                width,
                                height,
                                error,
                                ..
                            } => {
                                {
                                    let mut guard = privacy_display_ctrl.lock();
                                    guard.1 = None;
                                    guard.0 = if let Some(err) = error.clone() {
                                        PrivacyDisplayState::Error(err)
                                    } else if enabled {
                                        PrivacyDisplayState::On
                                    } else {
                                        PrivacyDisplayState::Off
                                    };
                                }
                                if error.is_none() {
                                    if enabled {
                                        current_monitor_shared_ctrl.store(0, Ordering::Relaxed);
                                    }
                                    if core_protocol::valid_stream_size(width, height)
                                        && size_limit.fit((width, height)) == (width, height)
                                    {
                                        let _ = monitor_resize_tx.send((width, height));
                                    }
                                }
                            }
                            ControlMessage::MicStatusAck { enabled, error, .. } => {
                                if enabled && error.is_none() {
                                    let sock = Arc::clone(&mic_video_socket);
                                    let is_run = Arc::clone(&is_running_ctrl_rx);
                                    let mut audio_tx = host_server::audio::AudioTx::default();
                                    match host_server::WasapiAudioCapture::start_microphone(
                                        move || is_run.load(Ordering::Acquire),
                                        move |pcm, ts_us| {
                                            audio_tx.send(
                                                session_id,
                                                core_protocol::ChannelId::AudioClientToHost,
                                                ts_us,
                                                pcm,
                                                |packet| {
                                                    let _ = sock.send_to(packet, host_video_addr);
                                                },
                                            );
                                        },
                                    ) {
                                        Ok(cap) => {
                                            *mic_capture_ctrl.lock() = Some(cap);
                                            let mut guard = mic_state_ctrl.lock();
                                            guard.0 = MicState::On;
                                            guard.1 = None;
                                        }
                                        Err(e) => {
                                            *mic_capture_ctrl.lock() = None;
                                            let mut guard = mic_state_ctrl.lock();
                                            guard.0 = MicState::Error(format!(
                                                "Не удалось открыть микрофон на клиенте: {e}"
                                            ));
                                            guard.1 = None;
                                        }
                                    }
                                } else {
                                    *mic_capture_ctrl.lock() = None;
                                    let mut guard = mic_state_ctrl.lock();
                                    guard.1 = None;
                                    guard.0 = if let Some(err) = error {
                                        MicState::Error(err)
                                    } else {
                                        MicState::Off
                                    };
                                }
                            }
                            ControlMessage::Pong {
                                sequence,
                                send_timestamp_us,
                                ..
                            } => {
                                if let Some(rtt) = heartbeat_rx.lock().pong(
                                    sequence,
                                    send_timestamp_us,
                                    Instant::now(),
                                ) {
                                    current_rtt_rx.store(rtt, Ordering::Relaxed);
                                }
                            }
                            ControlMessage::Disconnect { reason, .. } => {
                                tracing::warn!("Сервер завершил сеанс: {}", reason);
                                *disconnect_reason_ctrl.lock() = Some(reason);
                                is_running_ctrl_rx.store(false, Ordering::SeqCst);
                                cancel_ctrl_rx.notify_waiters();
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => {
                    tokio::select! {
                        _ = cancel_ctrl_rx.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            }
        }
    });

    // 7. Фоновый Ping каждую 1 секунду с мгновенной отменой через Notify
    let is_running_ping = Arc::clone(&is_running);
    let cancel_ping = Arc::clone(&cancel_notify);
    let ctrl_socket_ping = Arc::clone(&control_socket);
    let heartbeat_tx = Arc::clone(&heartbeat);
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(health::PING_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while is_running_ping.load(Ordering::Acquire) {
            tokio::select! {
                _ = cancel_ping.notified() => break,
                _ = ticks.tick() => {}
            }
            if !is_running_ping.load(Ordering::Acquire) {
                break;
            }
            let (sequence, send_timestamp_us) = heartbeat_tx.lock().ping(Instant::now());
            let ping = ControlMessage::Ping {
                session_id,
                sequence,
                send_timestamp_us,
            };
            if let Ok(b) = ping.to_packet() {
                let _ = ctrl_socket_ping.send_to(&b, host_ctrl_addr).await;
            }
        }
    });

    // 8. Передача пользовательского ввода с session_id и sequence (Zero-Allocation 1000 Hz)
    let is_running_input = Arc::clone(&is_running);
    let cancel_input = Arc::clone(&cancel_notify);
    let ctrl_socket_input = Arc::clone(&control_socket);
    let input_suspended_task = Arc::clone(&input_suspended);
    tokio::spawn(async move {
        let mut input_buf = [0u8; 96];
        let mut input_seq = 0u32;
        loop {
            let event = if !is_running_input.load(Ordering::Acquire) {
                // Releases were queued before cancellation. Drain them without
                // replaying pending key presses after the session ends.
                match input_rx.try_recv() {
                    Ok(ev @ InputEvent::Keyboard { is_down: false, .. }) => ev,
                    Ok(
                        ev @ InputEvent::MouseButton {
                            state: ButtonState::Released,
                            ..
                        },
                    ) => ev,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    _ = cancel_input.notified() => continue,
                    opt = input_rx.recv() => match opt {
                        Some(ev) => ev,
                        None => break,
                    },
                }
            };
            if (input_suspended_task.load(Ordering::Acquire)
                || !is_running_input.load(Ordering::Acquire))
                && !matches!(
                    &event,
                    InputEvent::Keyboard { is_down: false, .. }
                        | InputEvent::MouseButton {
                            state: ButtonState::Released,
                            ..
                        }
                )
            {
                continue;
            }
            input_seq = input_seq.wrapping_add(1);
            let pkt = InputPacket::new(session_id, input_seq, event);
            if let Ok(len) = pkt.write_to_slice(&mut input_buf) {
                let _ = ctrl_socket_input
                    .send_to(&input_buf[..len], host_ctrl_addr)
                    .await;
            }
        }
    });

    // 10. Задача отправки команд управления (NACK/IDR/ClientStats)
    let ctrl_socket_cmds = Arc::clone(&control_socket);
    let is_running_commands = Arc::clone(&is_running);
    tokio::spawn(async move {
        while let Some(msg) = control_cmd_rx.recv().await {
            if !is_running_commands.load(Ordering::Acquire)
                && !matches!(&msg, ControlMessage::Disconnect { .. })
            {
                continue;
            }
            if let Ok(bytes) = msg.to_packet() {
                let _ = ctrl_socket_cmds.send_to(&bytes, host_ctrl_addr).await;
            }
        }
    });

    // 11. Поток сборки видеопакетов (FrameReassembler + NACK) без вложенного Tokio runtime
    let is_running_rx = Arc::clone(&is_running);
    let video_socket_task = Arc::clone(&video_socket);
    let control_cmd_tx_rx = control_cmd_tx.clone();
    let current_rtt_stats = Arc::clone(&current_rtt_us);
    let audio_player = Arc::new(if config.audio_enabled {
        crate::audio_player::WasapiAudioPlayer::new().ok()
    } else {
        None
    });
    let audio_player_task = Arc::clone(&audio_player);
    let recovery_epoch_rx = Arc::clone(&recovery_epoch);

    let raw_frame_queue_rx = raw_frame_queue.clone();
    let receiver = std::thread::Builder::new()
        .name("video-receiver".into())
        .spawn(move || {
            let mut audio_rx = host_server::audio::AudioRx::default();
            let mut reassembler = FrameReassembler::new(Duration::from_millis(50));
            reassembler.set_expected_session_id(Some(session_id));

            let mut buf = [0u8; 2048];
            let mut nack_scratch: Vec<(u32, Vec<u16>)> = Vec::with_capacity(8);

            let punch_header = core_protocol::DatagramHeader::new_hole_punch(session_id);
            let punch_bytes = punch_header.as_bytes();
            let _ = video_socket_task.send_to(punch_bytes, host_video_addr);
            let mut last_punch_sent = Instant::now();

            let mut latest_rx_frame_id: Option<u32> = None;
            let mut order = DecodeOrder::default();
            let mut need_idr = false;
            let mut active_epoch = 0;
            let mut window = ReceiveWindow::default();
            let mut previous_complete = None;
            let mut sequence_gaps = 0u64;
            let mut nack_sent_window = 0u32;
            let mut last_stats_sent = Instant::now();
            let mut last_nack_instant = Instant::now() - Duration::from_millis(50);
            let mut last_idr_request = Instant::now() - Duration::from_secs(1);

            while is_running_rx.load(Ordering::Acquire) {
                let epoch = recovery_epoch_rx.load(Ordering::Acquire);
                if epoch != active_epoch {
                    active_epoch = epoch;
                    reassembler.set_expected_session_id(Some(session_id));
                    order = DecodeOrder::default();
                    need_idr = true;
                }
                need_idr |= order.expire(Instant::now());
                if need_idr && last_idr_request.elapsed() >= Duration::from_millis(200) {
                    let _ = control_cmd_tx_rx.send(ControlMessage::RequestKeyframe {
                        session_id,
                        reason: core_protocol::KeyframeReason::PacketLoss,
                    });
                    last_idr_request = Instant::now();
                }
                if last_punch_sent.elapsed() >= Duration::from_millis(500) {
                    let _ = video_socket_task.send_to(punch_bytes, host_video_addr);
                    last_punch_sent = Instant::now();
                }

                if last_stats_sent.elapsed() >= Duration::from_millis(1000) {
                    let (packets_lost_window, repaired_pkts, total_pkts) =
                        reassembler.take_loss_counts();
                    let kbps = window.take_kbps(last_stats_sent.elapsed());
                    rx_metrics.kbps.store(kbps, Ordering::Relaxed);
                    let gaps = std::mem::take(&mut sequence_gaps);
                    tracing::debug!(
                        kbps,
                        gaps,
                        missing = packets_lost_window,
                        repaired = repaired_pkts,
                        expected = total_pkts,
                        jitter_us = window.jitter_us,
                        "video receive"
                    );
                    let effective_lost = packets_lost_window
                        .saturating_add(repaired_pkts)
                        .min(total_pkts);
                    let loss_rate = if total_pkts >= 20 {
                        effective_lost as f32 / total_pkts as f32
                    } else {
                        0.0
                    };
                    let nack_count =
                        nack_sent_window.max(repaired_pkts.min(u32::MAX as u64) as u32);
                    let _ = control_cmd_tx_rx.send(ControlMessage::ClientStats {
                        session_id,
                        rtt_us: current_rtt_stats.load(Ordering::Relaxed),
                        jitter_us: window.jitter_us.round() as u32,
                        decode_latency_us: rx_metrics.decode_us.swap(0, Ordering::Relaxed),
                        render_latency_us: rx_metrics.render_us.swap(0, Ordering::Relaxed),
                        packet_loss_rate: loss_rate,
                        nack_sent_count: nack_count,
                    });
                    nack_sent_window = 0;
                    last_stats_sent = Instant::now();
                }

                match video_socket_task.recv_from(&mut buf) {
                    Ok((len, src)) => {
                        if src.ip() != host_ctrl_addr.ip() {
                            continue;
                        }

                        if len < core_protocol::DatagramHeader::SIZE
                            || buf[0] == core_protocol::MSG_TYPE_CONTROL
                        {
                            continue;
                        }

                        let (hdr, payload) = match core_protocol::DatagramHeader::parse(&buf[..len])
                        {
                            Ok(res) => res,
                            Err(_) => continue,
                        };

                        if hdr.get_session_id() != session_id {
                            continue;
                        }

                        if hdr.is_hole_punch() {
                            continue;
                        }

                        if matches!(
                            hdr.get_channel(),
                            Ok(core_protocol::ChannelId::AudioHostToClient)
                        ) {
                            if let Some(ref player) = *audio_player_task {
                                audio_rx.receive(hdr, payload, |pcm| player.queue_pcm(pcm));
                            }
                            continue;
                        }

                        let pkt_fid = hdr.get_frame_id();
                        let pkt_idx = hdr.get_packet_index();
                        let total_pkts = hdr.get_total_packets();
                        if total_pkts == 0
                            || pkt_idx >= total_pkts
                            || pkt_idx.checked_add(1).is_none()
                        {
                            continue;
                        }

                        latest_rx_frame_id = Some(match latest_rx_frame_id {
                            Some(prev) if !core_transport::is_newer_frame(pkt_fid, prev) => prev,
                            _ => pkt_fid,
                        });

                        let datagram = &buf[..len];
                        match reassembler.process_packet(datagram) {
                            Ok(Some(assembled_frame)) => {
                                let fid = assembled_frame.frame_id;
                                if previous_complete
                                    .is_none_or(|old| core_transport::is_newer_frame(fid, old))
                                {
                                    if let Some(old) = previous_complete {
                                        sequence_gaps += u64::from(fid.wrapping_sub(old) - 1);
                                    }
                                    previous_complete = Some(fid);
                                }
                                window.complete(
                                    assembled_frame.timestamp_us,
                                    Instant::now(),
                                    assembled_frame.data.len(),
                                );
                                tracing::trace!(
                                    frame_id = fid,
                                    pts_us = assembled_frame.timestamp_us,
                                    "reassembled"
                                );
                                if assembled_frame.is_keyframe {
                                    need_idr = false;
                                }
                                need_idr |=
                                    order.receive(assembled_frame, Instant::now(), |frame| {
                                        raw_frame_queue_rx.push(DecoderInput {
                                            frame,
                                            recovery_epoch: active_epoch,
                                        })
                                    });
                            }

                            Ok(None) => {
                                send_pending_nacks(
                                    &reassembler,
                                    session_id,
                                    Some(pkt_fid),
                                    &mut nack_scratch,
                                    &mut last_nack_instant,
                                    &mut nack_sent_window,
                                    &control_cmd_tx_rx,
                                );
                            }
                            Err(_) => {}
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        send_pending_nacks(
                            &reassembler,
                            session_id,
                            latest_rx_frame_id,
                            &mut nack_scratch,
                            &mut last_nack_instant,
                            &mut nack_sent_window,
                            &control_cmd_tx_rx,
                        );
                        continue;
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        });
    if let Err(error) = receiver {
        is_running.store(false, Ordering::Release);
        cancel_notify.notify_waiters();
        raw_frame_queue.close();
        handshake.release(session_id, "receiver_start_failed").await;
        return Err(format!("Не удалось запустить видеоприемник: {error}"));
    }

    let refresh_1to1 = if display.2 > 0 {
        display.2
    } else {
        target_fps.max(60)
    };

    let session = StreamingSession {
        _timer: core_transport::ScopedTimerPeriod::set(1),
        heartbeat,
        recovery_epoch,
        input_suspended,
        recovery: Recovery::new(now),
        next_refresh_request: now,
        session_id,
        input_tx,
        control_tx: control_cmd_tx,
        frame_queue,
        raw_frame_queue,
        buf_pool_tx: buf_pool_tx_session,
        device_reset_tx,
        initial_probe: Arc::downgrade(&probe),
        is_running,
        cancel_notify,
        current_rtt_us,
        metrics,
        current_monitor_shared,
        display_mode_1to1: (display.0, display.1, refresh_1to1),
        privacy_display_state,
        mic_state,
        mic_capture,
        disconnect_reason,
    };

    if !config.audio_enabled {
        let _ = session
            .control_tx
            .send(ControlMessage::SetHostAudioEnabled {
                session_id,
                enabled: false,
            });
    }
    if config.mic_auto_enable {
        session.toggle_mic();
    }

    Ok(session)
}

fn client_event_loop<T: 'static>(
    builder: &mut winit::event_loop::EventLoopBuilder<T>,
) -> Result<EventLoop<T>, winit::error::EventLoopError> {
    use windows::Win32::UI::Input::{RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_REMOVE};

    let event_loop = builder.build()?;
    // winit registers both mouse and keyboard here. Raw keyboard registration
    // can stop WH_KEYBOARD_LL callbacks while our own window has focus.
    // Keep DeviceEvent::MouseMotion and the regular WindowEvent::KeyboardInput
    // fallback. Any future listen_device_events() call resets both registrations.
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop
        usUsage: 0x06,     // Keyboard
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    // SAFETY: this process owns the registration. The single entry lives
    // through the synchronous call and RIDEV_REMOVE requires a null target.
    if let Err(error) =
        unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) }
    {
        tracing::warn!(%error, "Could not remove raw keyboard registration; system shortcuts may stay local");
    }
    Ok(event_loop)
}

/// Запуск клиента Remote-Ward (открывает Launcher UI с возможностью перехода в стрим)
pub async fn run_client(
    app_config: AppConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(_instance) = tray::Instance::acquire(true)? else {
        return Ok(());
    };
    run_client_inner(app_config, false, None)
}

pub async fn launch_from_args() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::launch_options::{parse, Launch};

    let launch = parse(std::env::args_os().skip(1))?;
    let Some(_instance) = tray::Instance::acquire(matches!(&launch, Launch::Manual(_)))? else {
        return Ok(());
    };
    match launch {
        Launch::Manual(host) => {
            let mut config = AppConfig::load();
            if let Some(host) = host {
                let host = host.to_string_lossy();
                let host = host.trim();
                if !host.is_empty() {
                    config.record_ip(host);
                }
            }
            run_client_inner(config, false, None)
        }
        Launch::Auto(dir) => {
            if let Err(error) = std::env::set_current_dir(&dir) {
                let exe = std::env::current_exe()?;
                let parent = exe.parent().ok_or("Не найдена папка приложения")?;
                std::env::set_current_dir(parent)?;
                return run_client_inner(
                    AppConfig::default(),
                    false,
                    Some(format!(
                        "Не удалось открыть папку настроек автозапуска: {error}"
                    )),
                );
            }
            let config = AppConfig::load();
            if matches!(windows_startup::status(), Ok(Registration::Current)) {
                run_client_inner(config, true, None)
            } else {
                run_client_inner(
                    config,
                    false,
                    Some(
                        "Автозапуск для этой копии Remote-Ward не подтверждён. Хост не запускался."
                            .into(),
                    ),
                )
            }
        }
    }
}

fn run_client_inner(
    app_config: AppConfig,
    windows_launch: bool,
    startup_error: Option<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!("============================================================");
    tracing::info!("              ЗАПУСК REMOTE-WARD LAUNCHER GUI               ");
    tracing::info!("============================================================");

    let event_loop = client_event_loop(&mut EventLoop::<tray::Event>::with_user_event())?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(32),
    ));

    let mut app = RemoteWardClientApp::new(app_config);
    let _ = app.keyboard.proxy.set(event_loop.create_proxy());
    app.tray_proxy = Some(event_loop.create_proxy());
    app.windows_launch = windows_launch;
    app.launcher_ui.startup_error = startup_error;
    event_loop.run_app(&mut app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE};
    use winit::platform::windows::EventLoopBuilderExtWindows;

    #[test]
    fn launcher_tracks_smooth_scroll_until_it_settles() {
        let ctx = egui::Context::default();
        let mut offsets = Vec::new();
        for frame in 0..60 {
            let mut input = egui::RawInput {
                time: Some(frame as f64 / 120.0),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(880., 580.),
                )),
                ..Default::default()
            };
            input
                .events
                .push(egui::Event::PointerMoved(egui::pos2(200., 100.)));
            if frame == 2 {
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0., -1.),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let area = egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.allocate_space(egui::vec2(800., 1600.));
                    });
                    offsets.push(area.state.offset.y);
                });
            });
            if (2..10).contains(&frame) {
                assert!(ctx.input(launcher_scrolling));
            }
        }
        assert!(offsets.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(offsets.windows(2).filter(|pair| pair[0] < pair[1]).count() > 5);
        assert!(!ctx.input(launcher_scrolling));
    }

    #[test]
    fn hud_without_mouse_presses_sends_nothing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut held = HeldMouseButtons::default();
        held.release(&tx);
        held.forward(&tx, MouseButton::Right, ButtonState::Released);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn focus_loss_releases_only_forwarded_buttons_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut held = HeldMouseButtons::default();
        for button in [MouseButton::Left, MouseButton::X2] {
            held.forward(&tx, button, ButtonState::Pressed);
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::MouseButton {
                    button,
                    state: ButtonState::Pressed
                }
            );
        }
        held.release(&tx);
        held.release(&tx);
        held.forward(&tx, MouseButton::Left, ButtonState::Released);
        for button in [MouseButton::Left, MouseButton::X2] {
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::MouseButton {
                    button,
                    state: ButtonState::Released
                }
            );
        }
        assert!(rx.try_recv().is_err());
    }

    // Query only this process's registrations. No hook, visible window or synthetic input.
    #[test]
    fn client_keeps_raw_mouse_without_raw_keyboard() {
        let _event_loop = client_event_loop(EventLoop::builder().with_any_thread(true)).unwrap();
        let mut devices = [RAWINPUTDEVICE::default(); 16];
        let mut capacity = devices.len() as u32;
        // SAFETY: devices has capacity initialized entries and both pointers stay
        // valid for this synchronous query. The return value is checked before slicing.
        let count = unsafe {
            GetRegisteredRawInputDevices(
                Some(devices.as_mut_ptr()),
                &mut capacity,
                size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        assert_ne!(count, u32::MAX, "{}", std::io::Error::last_os_error());
        let devices = &devices[..count as usize];
        let registered = |usage| {
            devices
                .iter()
                .any(|d| d.usUsagePage == 1 && d.usUsage == usage)
        };
        assert!(registered(2), "missing raw mouse: {devices:?}");
        assert!(
            !registered(6),
            "raw keyboard conflicts with the hook: {devices:?}"
        );
    }
}

#[cfg(test)]
mod receive_tests {
    use super::*;
    #[test]
    fn cursor_ignores_bars_and_preserves_corners() {
        let map = |x, y| cursor_pixel((x, y), (10., 20., 1280., 720.), (960, 540));
        assert_eq!(map(9., 20.), None);
        assert_eq!(map(10., 740.), None);
        assert_eq!(map(10., 20.), Some((0, 0)));
        assert_eq!(map(1289., 739.), Some((959, 539)));
    }

    #[test]
    fn handshake_validates_exact_stream_before_allocation() {
        let reply = core_protocol::ServerHello {
            session_id: 1,
            width: 320,
            height: 240,
            ..Default::default()
        };
        let validate = |v: &core_protocol::ServerHello| validate_reply(v, &[VideoCodec::H264], 60);
        assert!(validate(&reply).is_ok());
        for fps in [14, 15, 30, 60, 120, 144, 145] {
            let response = core_protocol::ServerHello {
                target_fps: fps,
                ..reply.clone()
            };
            assert_eq!(
                validate_reply(&response, &[VideoCodec::H264], fps).is_ok(),
                (15..=144).contains(&fps)
            );
        }
        for invalid in [
            core_protocol::ServerHello {
                protocol_version: 2,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                selected_codec: VideoCodec::HEVC,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                target_fps: 30,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                width: u32::MAX,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                height: 239,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                session_id: 0,
                ..reply.clone()
            },
        ] {
            assert!(validate(&invalid).is_err());
        }
    }

    #[test]
    fn goodput_and_jitter_use_deltas_and_ignore_old_timestamps() {
        let start = Instant::now();
        let mut w = ReceiveWindow::default();
        w.complete(100, start, 1000);
        w.complete(1100, start + Duration::from_micros(1160), 1000);
        w.complete(1, start + Duration::from_micros(1200), 500);
        assert_eq!(w.jitter_us, 10.0);
        assert_eq!(w.take_kbps(Duration::from_millis(2000)), 10);
        assert_eq!(w.take_kbps(Duration::from_secs(1)), 0);
    }

    #[test]
    fn decoded_frame_queue_drops_oldest_and_recycles_cpu_buffer() {
        let (pool_tx, pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(4);
        let q = DecodedFrameQueue::new(2, pool_tx);
        for id in [1u32, 2, 3] {
            q.push(StreamFrame {
                width: id,
                height: id,
                latency_us: 0,
                recovery_epoch: 0,
                payload: StreamFrameData::Cpu {
                    data: vec![id as u8; 8],
                },
            });
        }
        // Frame 1 must have been evicted and its buffer recycled back to pool.
        let recycled = pool_rx.try_recv().expect("oldest CPU buffer recycled");
        assert_eq!(recycled, vec![1u8; 8]);
        let mut drained = Vec::new();
        q.drain_into(&mut drained);
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].width, 2);
        assert_eq!(drained[1].width, 3);
    }

    #[test]
    fn reorder_repaired_reference_before_successor() {
        let mut order = DecodeOrder::default();
        let now = Instant::now();
        let mut out = Vec::new();
        for id in [10, 12, 11, 14] {
            assert!(!order.receive(
                core_transport::ReassembledFrame {
                    frame_id: id,
                    session_id: 1,
                    timestamp_us: 0,
                    data: vec![],
                    is_keyframe: id == 10
                },
                now,
                |f| {
                    out.push(f.frame_id);
                    false
                }
            ));
        }
        assert_eq!(out, [10, 11, 12]);
        assert!(order.expire(now + Duration::from_millis(51)));
    }
    #[test]
    fn raw_frame_queue_drops_oldest_on_overflow_and_idr_clears_backlog() {
        let q = RawFrameQueue::new(2);
        let make = |fid: u32, keyframe: bool| DecoderInput {
            frame: core_transport::ReassembledFrame {
                session_id: 1,
                frame_id: fid,
                timestamp_us: fid as u64,
                is_keyframe: keyframe,
                data: vec![fid as u8],
            },
            recovery_epoch: 0,
        };
        assert!(!q.push(make(1, false)));
        assert!(!q.push(make(2, false)));
        // 3rd P-frame overflows -> drops oldest (1), keeps (2, 3) and reports drop.
        assert!(q.push(make(3, false)));
        // Incoming IDR clears stale backlog (2, 3) and is never dropped.
        assert!(!q.push(make(4, true)));
        let popped = q.pop_blocking().unwrap();
        assert_eq!(popped.frame.frame_id, 4);
        assert!(popped.frame.is_keyframe);
    }
}
