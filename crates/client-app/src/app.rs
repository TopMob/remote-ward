mod bench;
mod input_controller;
#[cfg(test)]
mod peer_baseline;
mod repair;
#[cfg(test)]
mod repair_tests;
mod resolution;
mod session_runtime;
#[cfg(test)]
mod soak;
mod window;
pub use input_controller::InputSender;
use input_controller::*;
use session_runtime::*;
use window::client_event_loop;
pub mod handshake;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedCursorShape {
    pub shape_id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPos {
    pub shape_id: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

#[derive(Default, Debug)]
pub struct RemoteCursorState {
    pub active: bool,
    pub revision: u64,
    pub shape: Option<Arc<DecodedCursorShape>>,
    pub pos: Option<CursorPos>,
}

impl RemoteCursorState {
    pub(super) fn activate(&mut self) {
        self.active = true;
    }

    pub(super) fn set_shape(&mut self, shape: DecodedCursorShape) -> bool {
        if !self.active {
            return false;
        }
        let shape_id = shape.shape_id;
        self.shape = Some(Arc::new(shape));
        if self
            .pos
            .is_some_and(|p| p.visible && p.shape_id == shape_id)
        {
            self.revision = self.revision.wrapping_add(1);
            return true;
        }
        false
    }

    pub(super) fn set_pos(&mut self, pos: CursorPos) -> bool {
        if !self.active || self.pos == Some(pos) {
            return false;
        }
        self.pos = Some(pos);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(super) fn render_snapshot(&self) -> Option<(Arc<DecodedCursorShape>, i32, i32)> {
        if !self.active {
            return None;
        }
        let pos = self.pos?;
        if !pos.visible {
            return None;
        }
        let shape = self.shape.as_ref()?;
        if shape.shape_id != pos.shape_id {
            return None;
        }
        Some((Arc::clone(shape), pos.x, pos.y))
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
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
    queued_at: Instant,
    pub width: u32,
    pub height: u32,
    pub latency_us: u64,
    recovery_epoch: u64,
    pub payload: StreamFrameData,
}

#[derive(Default)]
struct VideoMetrics {
    progress: parking_lot::Mutex<health::Progress>,
    unreachable: AtomicU32,
    refreshing: AtomicU32,
    view_interrupted: AtomicBool,
    input_wait: parking_lot::Mutex<bench::Timings>,
    startup_us: AtomicU64,
    network: parking_lot::Mutex<crate::launcher::NetworkSample>,
    details: parking_lot::Mutex<crate::launcher::HostDetails>,
    last_idr_request: parking_lot::Mutex<Option<Instant>>,
    kbps: AtomicU32,
    presented: AtomicU32,
    assembled_gap: bench::FrameGap,
    presented_gap: bench::FrameGap,
    video_present_busy: AtomicU32,
    decode_us: AtomicU32,
    render_us: AtomicU32,
}

#[derive(Default)]
struct ReceiveWindow {
    bytes: u64,
    previous: Option<(u64, Instant)>,
    jitter_us: f64,
    arrival_excess_max_us: Option<u64>,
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
            self.arrival_excess_max_us = self
                .arrival_excess_max_us
                .max(Some(delta.saturating_sub(pts - prev)));
            self.jitter_us += (variation as f64 - self.jitter_us) / 16.0;
        }
        self.previous = Some((pts, now));
    }

    fn take_kbps(&mut self, elapsed: Duration) -> u32 {
        kbps_for_bytes(std::mem::take(&mut self.bytes), elapsed)
    }
}

fn kbps_for_bytes(bytes: u64, elapsed: Duration) -> u32 {
    (bytes as f64 * 0.008 / elapsed.as_secs_f64()).round() as u32
}

pub struct DecodedFrameQueue {
    gap: bench::FrameGap,
    age: bench::QueueAge,
    decoded: AtomicU32,
    evicted: AtomicU32,
    proxy: std::sync::OnceLock<Option<EventLoopProxy<tray::Event>>>,
    inner: parking_lot::Mutex<std::collections::VecDeque<StreamFrame>>,
    capacity: usize,
    buf_pool_tx: crossbeam_channel::Sender<Vec<u8>>,
}

impl DecodedFrameQueue {
    fn new(capacity: usize, buf_pool_tx: crossbeam_channel::Sender<Vec<u8>>) -> Self {
        Self {
            age: bench::QueueAge::new(),
            gap: bench::FrameGap::default(),
            decoded: AtomicU32::new(0),
            evicted: AtomicU32::new(0),
            proxy: Default::default(),
            inner: parking_lot::Mutex::new(std::collections::VecDeque::with_capacity(capacity)),
            capacity: capacity.max(1),
            buf_pool_tx,
        }
    }

    fn push(&self, frame: StreamFrame) {
        let mut q = self.inner.lock();
        self.gap.record(frame.queued_at);
        self.decoded.fetch_add(1, Ordering::Relaxed);
        while q.len() >= self.capacity {
            if let Some(evicted) = q.pop_front() {
                self.evicted.fetch_add(1, Ordering::Relaxed);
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
        if let Some(oldest) = q.front() {
            self.age.observe(Some(oldest.queued_at));
        }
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

const DECODE_ORDER_MAX_PENDING: usize = 6;
const RAW_FRAME_QUEUE_CAPACITY: usize = 8;

/// Адаптивное окно ожидания пропущенного кадра в `DecodeOrder` по текущему RTT.
#[inline]
fn decode_order_wait_budget(rtt_us: u32) -> Duration {
    let rtt_ms = (rtt_us / 1000) as u64;
    Duration::from_millis((rtt_ms.saturating_mul(2).saturating_add(10)).clamp(20, 50))
}

/// Короткий порог раннего сброса, когда пропущенный кадр отсутствует в сборщике `FrameReassembler`.
#[inline]
fn decode_order_missing_budget(target_fps: u32) -> Duration {
    let frame_ms = 1000 / u64::from(target_fps.max(1));
    Duration::from_millis(frame_ms.clamp(12, 25))
}

/// Адаптивный интервал между повторными запросами ключевого кадра (`RequestKeyframe`).
#[inline]
fn keyframe_request_cooldown(rtt_us: u32) -> Duration {
    let rtt_ms = (rtt_us / 1000) as u64;
    Duration::from_millis((rtt_ms.saturating_mul(2).saturating_add(30)).clamp(60, 200))
}

fn try_send_keyframe_request(
    last_sent: &parking_lot::Mutex<Option<Instant>>,
    control_tx: &mpsc::UnboundedSender<ControlMessage>,
    session_id: u64,
    rtt_us: u32,
    reason: core_protocol::KeyframeReason,
    now: Instant,
) -> bool {
    let cooldown = keyframe_request_cooldown(rtt_us);
    let mut guard = last_sent.lock();
    if guard.is_some_and(|at| now.saturating_duration_since(at) < cooldown) {
        return false;
    }
    *guard = Some(now);
    drop(guard);
    control_tx
        .send(ControlMessage::RequestKeyframe { session_id, reason })
        .is_ok()
}

#[derive(Default)]
struct DecodeOrder {
    last: Option<u32>,
    pending: Vec<(core_transport::ReassembledFrame, Instant)>,
    gap_since: Option<Instant>,
}

impl DecodeOrder {
    fn next_expected(&self) -> Option<u32> {
        self.last.map(|last| last.wrapping_add(1))
    }

    fn expire(
        &mut self,
        now: Instant,
        wait_budget: Duration,
        missing_budget: Duration,
        next_is_pending: bool,
    ) -> bool {
        let Some(since) = self.gap_since else {
            return false;
        };
        let limit = if next_is_pending {
            wait_budget
        } else {
            wait_budget.min(missing_budget)
        };
        if now.duration_since(since) >= limit {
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
        if !frame.is_keyframe && self.last.is_none() {
            return true;
        }
        if frame.is_keyframe {
            self.pending
                .retain(|(p, _)| core_transport::is_newer_frame(p.frame_id, frame.frame_id));
            self.last = Some(frame.frame_id.wrapping_sub(1));
        }
        if !self
            .pending
            .iter()
            .any(|(p, _)| p.frame_id == frame.frame_id)
        {
            self.pending.push((frame, now));
        }
        while let Some(last) = self.last {
            let next = last.wrapping_add(1);
            let Some(pos) = self.pending.iter().position(|(p, _)| p.frame_id == next) else {
                break;
            };
            if send(self.pending.swap_remove(pos).0) {
                *self = Self::default();
                return true;
            }
            self.last = Some(next);
        }
        if self.pending.is_empty() {
            self.gap_since = None;
        } else if self.pending.len() >= DECODE_ORDER_MAX_PENDING {
            *self = Self::default();
            return true;
        } else {
            self.gap_since = self.pending.iter().map(|(_, at)| *at).min();
        }
        false
    }
}

type PendingInputs = core_transport::ReferenceQueue<(DecoderInput, Option<Instant>)>;
struct RawFrameQueue {
    inputs: AtomicU32,
    generation: Arc<AtomicU64>,
    repaired_inputs: AtomicU32,
    age: bench::QueueAge,
    state: parking_lot::Mutex<(PendingInputs, bool)>,
    notify: parking_lot::Condvar,
}
impl RawFrameQueue {
    fn new(capacity: usize) -> Self {
        Self {
            age: bench::QueueAge::new(),
            generation: Arc::new(AtomicU64::new(0)),
            inputs: AtomicU32::new(0),
            repaired_inputs: AtomicU32::new(0),
            state: parking_lot::Mutex::new((core_transport::ReferenceQueue::new(capacity), false)),
            notify: parking_lot::Condvar::new(),
        }
    }
    fn push(&self, input: DecoderInput) -> bool {
        let mut guard = self.state.lock();
        if guard.1 {
            return false;
        }
        let keyframe = input.frame.is_keyframe;
        let broken = guard
            .0
            .push((input, self.age.timestamp()), keyframe, |_| {});
        self.notify.notify_one();
        broken
    }
    fn pop_blocking(&self) -> Option<DecoderInput> {
        let mut guard = self.state.lock();
        loop {
            if let Some((item, queued_at)) = guard.0.pop_front() {
                if item.recovery_epoch != self.generation.load(Ordering::Acquire) {
                    continue;
                }
                self.inputs.fetch_add(1, Ordering::Relaxed);
                if item.frame.repaired {
                    self.repaired_inputs.fetch_add(1, Ordering::Relaxed);
                }
                self.age.observe(queued_at);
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

#[derive(Default)]
struct Microphone {
    generation: u64,
    pending: Option<(bool, Instant)>,
    capture: Option<host_server::WasapiAudioCapture>,
    error: Option<String>,
    host_ready: bool,
}
impl Microphone {
    fn advance(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    fn reconcile(&mut self, generation: u64, ready: Option<bool>) -> Option<bool> {
        if self.pending.is_some() || generation > self.generation {
            return None;
        }
        let desired = self.capture.is_some();
        if generation < self.generation {
            return Some(desired);
        }
        self.host_ready = ready == Some(true);
        if desired == ready.is_some() {
            return None;
        }
        self.advance();
        if desired {
            self.pending = Some((true, Instant::now()));
        }
        Some(desired)
    }

    fn accepts(&self, generation: u64, enabled: bool, failed: bool) -> bool {
        if generation != self.generation {
            return false;
        }
        self.pending.is_some_and(|(desired, since)| {
            since.elapsed() < Duration::from_secs(5) && (desired == enabled || (desired && failed))
        })
    }

    fn retry(&mut self, now: Instant) -> Option<bool> {
        let (desired, since) = self.pending?;
        if now.duration_since(since) < Duration::from_secs(5) {
            return Some(desired);
        }
        self.pending = None;
        self.advance();
        self.capture = None;
        self.error = Some("Хост не подтвердил переключение микрофона".into());
        Some(false)
    }

    fn status(&self) -> MicState {
        if self.pending.is_some() {
            return MicState::Switching;
        }
        if let Some(cap) = &self.capture {
            if !self.host_ready {
                return MicState::Waiting("Восстанавливаем виртуальный аудиовход хоста".into());
            }
            if !cap.ready() {
                return MicState::Waiting("Ожидаем подключения микрофона".into());
            }
            return MicState::On;
        }
        self.error.clone().map_or(MicState::Off, MicState::Error)
    }
}

struct StartupTiming {
    started: Instant,
    prepared: Instant,
    reply_at: Instant,
    decoder_ready: Instant,
}

impl StartupTiming {
    fn summary(&self, presented: Instant) -> String {
        format!(
            "Старт {} мс  ·  Подготовка {}  ·  Согласование {}  ·  Декодер {}  ·  До показа {} мс",
            (presented - self.started).as_millis(),
            (self.prepared - self.started).as_millis(),
            (self.reply_at - self.prepared).as_millis(),
            (self.decoder_ready - self.reply_at).as_millis(),
            (presented - self.decoder_ready).as_millis()
        )
    }
}

struct PendingPresentation {
    queued_at: Instant,
    recovery_epoch: u64,
    width: u32,
    height: u32,
    latency_us: u64,
    render_start: Instant,
}

pub struct StreamingSession {
    pending_presentation: Option<PendingPresentation>,
    startup: StartupTiming,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _decoder: DecoderWorker,
    receiver: Option<std::thread::JoinHandle<()>>,
    _timer: core_transport::ScopedTimerPeriod,
    metrics: Arc<VideoMetrics>,
    heartbeat: Arc<parking_lot::Mutex<Heartbeat>>,
    recovery_epoch: Arc<AtomicU64>,
    input_suspended: Arc<AtomicBool>,
    recovery: Recovery,
    pub session_id: u64,
    pub input_tx: InputSender,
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
    microphone: Arc<parking_lot::Mutex<Microphone>>,
    sound: Arc<crate::audio_player::Sound>,
    clipboard: Option<Arc<host_server::clipboard::Progress>>,
    transfer: Option<host_server::transfer::Handle>,
    pub cursor_state: Arc<parking_lot::Mutex<RemoteCursorState>>,
    pub disconnect_reason: Arc<parking_lot::Mutex<Option<String>>>,
}

impl StreamingSession {
    fn request_refresh(&self) {
        try_send_keyframe_request(
            &self.metrics.last_idr_request,
            &self.control_tx,
            self.session_id,
            self.current_rtt_us.load(Ordering::Relaxed),
            core_protocol::KeyframeReason::DecoderReset,
            Instant::now(),
        );
    }

    fn accepts_input(&self) -> bool {
        self.is_running.load(Ordering::Acquire)
            && !self.input_suspended.load(Ordering::Acquire)
            && self.recovery.status() == Status::Live
    }

    fn reset_decoder(&self, probe: &Arc<DecoderProbe>) {
        let _ = self.device_reset_tx.send(probe.clone());
        self.recovery_epoch.fetch_add(1, Ordering::AcqRel);
        *self.metrics.last_idr_request.lock() = Some(Instant::now());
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
        self.select_monitor(next_idx);
    }

    fn select_monitor(&self, next_idx: u32) {
        if !self.privacy_display_state.lock().0.physical() {
            return;
        }
        let _ = self.control_tx.send(ControlMessage::SwitchMonitor {
            session_id: self.session_id,
            monitor_index: next_idx,
        });
    }

    fn expire_privacy_switch(&self, now: Instant) {
        let mut state = self.privacy_display_state.lock();
        if state
            .1
            .is_some_and(|since| now.duration_since(since) >= Duration::from_secs(8))
        {
            state.0 = PrivacyDisplayState::Error(
                "Хост не подтвердил состояние экранов. Можно восстановить мониторы.".into(),
                None,
            );
            state.1 = None;
        }
    }

    fn toggle_privacy_display(&self) {
        let mut guard = self.privacy_display_state.lock();
        if matches!(guard.0, PrivacyDisplayState::Switching) {
            return;
        }
        let enable = guard.0.physical();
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
        self.microphone.lock().status()
    }

    fn toggle_mic(&self) {
        let mut mic = self.microphone.lock();
        if mic.pending.is_some() {
            return;
        }
        let enable = mic.capture.take().is_none();
        mic.error = None;
        mic.advance();
        mic.pending = Some((enable, Instant::now()));
        let _ = self.control_tx.send(ControlMessage::SetMicEnabled {
            generation: mic.generation,
            session_id: self.session_id,
            enabled: enable,
        });
    }
}

impl Drop for StreamingSession {
    fn drop(&mut self) {
        if let Some(progress) = &self.clipboard {
            progress.cancel();
        }
        *self.microphone.lock() = Microphone::default();
        self.cursor_state.lock().reset();
        self.is_running.store(false, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        self.raw_frame_queue.close();
        self.frame_queue.clear();
        if let Some(t) = self.receiver.take() {
            join_thread(t);
        }
        finish_tasks(std::mem::take(&mut self.tasks));
    }
}

fn finish_tasks(tasks: Vec<tokio::task::JoinHandle<()>>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        for mut task in tasks {
            rt.spawn(async move {
                if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                    task.abort();
                    let _ = task.await;
                }
            });
        }
    } else {
        for task in tasks {
            task.abort();
        }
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
    connection_task: Option<tokio::task::JoinHandle<()>>,
    pub pending_cancel: Option<(Arc<AtomicBool>, Arc<Notify>)>,
    pub connecting_target: Option<String>,
    last_connection_target: Option<String>,
    auto_reconnect: Option<(String, health::AutoReconnect)>,
    closing: bool,
    exit_deadline: Option<Instant>,
    tray: Option<Tray>,
    tray_proxy: Option<EventLoopProxy<tray::Event>>,
    window_hidden: bool,
    windows_launch: bool,
    last_startup_refresh: Option<Instant>,
    launcher_next_draw: Option<Instant>,
    clear_stream_notice: bool,
    needs_redraw: bool,
    hud_dirty: bool,
    pub host_handle: Option<HostHandle>,
    pub renderer: Option<crate::renderer::D3D11Renderer>,
    visibility: health::Visibility,
    shortcuts: Option<shortcuts::ShortcutHook>,
    shortcut_retry: Option<Instant>,
    keyboard: Arc<shortcuts::Capture>,
    shortcut_error: Option<String>,
    mouse_captured: bool,
    os_cursor_hidden_for_remote: bool,
    last_cursor_revision: u64,
    cursor_in_bar: bool,
    last_cursor_pixel: Option<(u32, u32)>,
    drained_frames: Vec<StreamFrame>,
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

fn launcher_wait(connecting: bool, requested: Duration) -> Duration {
    if connecting {
        Duration::from_millis(16)
    } else {
        requested.clamp(Duration::from_millis(33), Duration::from_millis(250))
    }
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
            connection_task: None,
            pending_cancel: None,
            connecting_target: None,
            last_connection_target: None,
            auto_reconnect: None,
            closing: false,
            exit_deadline: None,
            tray: None,
            tray_proxy: None,
            window_hidden: false,
            windows_launch: false,
            last_startup_refresh: None,
            launcher_next_draw: None,
            clear_stream_notice: false,
            needs_redraw: false,
            hud_dirty: false,
            host_handle: None,
            renderer: None,
            visibility: Default::default(),
            shortcuts: None,
            shortcut_retry: None,
            keyboard: Arc::default(),
            shortcut_error: None,
            mouse_captured: false,
            os_cursor_hidden_for_remote: false,
            last_cursor_revision: 0,
            cursor_in_bar: false,
            last_cursor_pixel: None,
            drained_frames: Vec::new(),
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

    fn stream_notice(&self) -> Option<String> {
        if let Some((_, ref ar)) = self.auto_reconnect {
            let attempt = ar.attempt().max(1);
            return Some(format!(
                "Связь потеряна. Переподключение (попытка {attempt}/{})…",
                health::AutoReconnect::MAX_ATTEMPTS
            ));
        }
        let recovery = &self.session.as_ref()?.recovery;
        match recovery.status() {
            Status::Starting => Some("Ожидаем первый кадр…".into()),
            Status::Unreachable => Some("Хост не отвечает. Ожидаем восстановления связи…".into()),
            Status::Refreshing => Some(recovery.diagnosis().map_or_else(
                || "Хост отвечает. Восстанавливаем видео…".into(),
                |(reason, action)| format!("{reason}.\n{action}"),
            )),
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
        session.expire_privacy_switch(now);
        let previous = session.recovery.status();
        let last_pong = session.heartbeat.lock().last_pong();
        let minimized = self.window.as_ref().is_none_or(|window| {
            let size = window.inner_size();
            size.width == 0 || size.height == 0 || window.is_minimized() == Some(true)
        });
        let view = self.visibility.view(now, minimized);
        let generation = session.recovery_epoch.load(Ordering::Acquire);
        let progress = *session.metrics.progress.lock();
        let action = session
            .recovery
            .poll(now, last_pong, generation, view, progress);
        let status = session.recovery.status();
        if view != health::View::Visible {
            session
                .metrics
                .view_interrupted
                .store(true, Ordering::Relaxed);
        }
        if status != previous {
            match status {
                Status::Unreachable => {
                    session.metrics.unreachable.fetch_add(1, Ordering::Relaxed);
                }
                Status::Refreshing => {
                    session.metrics.refreshing.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            tracing::info!(
                session_id = session.session_id,
                ?previous,
                ?status,
                "stream health changed"
            );
        }
        let release = (view == health::View::Hidden
            || matches!(status, Status::Unreachable | Status::Refreshing)
            || matches!(
                action,
                health::Action::ResetDecoder | health::Action::RecreateRenderer
            ))
            && !session.input_suspended.swap(true, Ordering::AcqRel);
        if status == Status::Refreshing && previous == Status::Unreachable {
            session.recovery_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if status == Status::Expired {
            let error = if now.duration_since(last_pong) >= health::SUSPECT_AFTER {
                "Хост перестал отвечать. Проверьте, включён ли он и доступна ли сеть."
            } else {
                "Хост отвечает, но видео не удалось восстановить."
            };
            self.begin_auto_reconnect(error.into());
            return;
        } else if release {
            self.release_held_inputs();
            self.modifiers = Default::default();
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        match action {
            health::Action::None
            | health::Action::WaitForRepair
            | health::Action::WaitForKeyframe => {}
            health::Action::Snapshot => session.request_refresh(),
            health::Action::ResetDecoder | health::Action::RecreateRenderer => {
                if session.recovery_epoch.load(Ordering::Acquire) != generation {
                    return;
                }
                tracing::info!(?action, generation, "recovering video");
                if action == health::Action::ResetDecoder {
                    session.reset_decoder(&self.launcher_ui.decoder_probe);
                } else {
                    self.recreate_stream_renderer();
                }
            }
        }
    }

    fn build_hud_draw_data(&mut self) -> (LauncherAction, Option<EguiDrawData>) {
        self.launcher_ui.privacy_display_state =
            self.session.as_ref().map_or(PrivacyDisplayState::Off, |s| {
                s.privacy_display_state.lock().0.clone()
            });
        self.launcher_ui.mic_state = self
            .session
            .as_ref()
            .map_or(MicState::Off, |s| s.current_mic_state());
        let notice = self.stream_notice();
        self.hud_dirty = false;
        if notice.is_none() {
            if let Some(session) = &self.session {
                let hud = &mut self.launcher_ui.hud;
                hud.recovery = session.recovery.diagnosis();
                if let Some(screens) = hud.probe() {
                    let _ = session.control_tx.send(ControlMessage::HudProbe {
                        session_id: session.session_id,
                        screens,
                    });
                }
                let details = session.metrics.details.lock();
                if details.updated != hud.details.updated {
                    hud.details = details.clone();
                }
                hud.monitor = session.current_monitor_shared.load(Ordering::Relaxed);
            }
        }
        let mut hud_action = LauncherAction::None;
        let mut overlay_draw_data = None;
        let rtt = self.session.as_ref().map_or(0.0, |s| {
            s.current_rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
        });
        let network = self
            .session
            .as_ref()
            .map(|s| *s.metrics.network.lock())
            .unwrap_or_default();
        let fps = self.last_fps;
        let decode_ms = self.last_decode_ms;
        let bitrate = self.session.as_ref().map_or(0.0, |s| {
            s.metrics.kbps.load(Ordering::Relaxed) as f32 / 1000.0
        });

        if let (Some(ref window), Some(ref mut state)) = (&self.window, &mut self.egui_winit_state)
        {
            let raw_input = state.take_egui_input(window);
            if notice.is_none() {
                self.launcher_ui
                    .hud
                    .sample(rtt, fps, decode_ms, bitrate, network);
            }
            let full_output = self.egui_ctx.run(raw_input, |ctx| {
                hud_action = if let Some(ref notice) = notice {
                    LauncherUI::draw_stream_notice(ctx, notice)
                } else {
                    let ui = &mut self.launcher_ui;
                    ui.hud.draw(
                        ctx,
                        &ui.privacy_display_state,
                        &ui.mic_state,
                        &mut ui.relative_mouse,
                    )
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
        self.last_cursor_pixel = None;
        self.launcher_ui.show_overlay = opening;
        self.launcher_ui.hud.close_panel();
        self.hud_dirty = opening;
        self.clear_stream_notice = !opening;
        self.egui_ctx.memory_mut(|m| {
            m.close_popup();
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        self.sync_stream_input();
        self.sync_remote_cursor_visibility();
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

    fn teardown_session_keep_fullscreen(&mut self, reason: &'static str, reconnect: bool) {
        if let Some(renderer) = &mut self.renderer {
            renderer.leave_stream(reconnect);
        }
        if let Some((flag, notify)) = self.pending_cancel.take() {
            flag.store(false, Ordering::SeqCst);
            notify.notify_waiters();
        }
        if let Some(task) = self.connection_task.take() {
            finish_tasks(vec![task]);
        }
        self.release_held_inputs();
        self.modifiers = Default::default();

        if let Some(ref session) = self.session {
            session.cursor_state.lock().reset();
            let _ = session.control_tx.send(ControlMessage::Disconnect {
                session_id: session.session_id,
                reason: reason.into(),
            });
            session.is_running.store(false, Ordering::SeqCst);
            session.cancel_notify.notify_waiters();
        }
        self.session = None;
        self.clear_stream_notice = false;
        self.needs_redraw = false;
        self.last_cursor_pixel = None;
        self.last_cursor_revision = 0;
        self.os_cursor_hidden_for_remote = false;
        self.drained_frames.clear();
        self.connecting_target = None;
        self.session_rx = None;
        self.launcher_ui.connecting_addr = None;
        self.launcher_ui.show_overlay = false;
        self.launcher_ui.hud = Default::default();
        self.launcher_ui.privacy_display_state = PrivacyDisplayState::Off;
        self.launcher_ui.mic_state = MicState::Off;
        if let Some(ref window) = self.window {
            window.set_cursor_visible(true);
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
        }
    }

    fn begin_auto_reconnect(&mut self, fallback_error: String) {
        self.start_reconnect("client_auto_reconnect", fallback_error);
    }

    fn start_reconnect(&mut self, reason: &'static str, fallback_error: String) {
        let Some(target) = self.last_connection_target.clone() else {
            self.failed_session(fallback_error);
            return;
        };
        tracing::info!(%target, "starting bounded fullscreen auto-reconnect");
        self.teardown_session_keep_fullscreen(reason, true);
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
        self.teardown_session_keep_fullscreen(reason, false);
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
            self.launcher_next_draw = None;
            window.set_visible(true);
            window.set_minimized(false);
            window.focus_window();
            self.last_startup_refresh = None;
        }
        if self.renderer.is_none() {
            self.try_recreate_renderer(true);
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
        let had_session = self.session.is_some();
        self.disconnect_to_launcher();
        self.closing = true;
        if let Some(h) = self.host_handle.as_ref() {
            h.host.stop();
            if let Some(window) = self.window.as_ref() {
                window.set_title("Remote-Ward — остановка хоста…");
            }
        } else if had_session {
            // Allow the detached control task a brief window to flush Disconnect over UDP.
            self.exit_deadline = Some(Instant::now() + Duration::from_millis(60));
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(60),
            ));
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
            && !self.launcher_ui.service.owns_host()
            && !self.launcher_ui.devices.installing()
            && self.connecting_target.is_none()
            && self.auto_reconnect.is_none()
        {
            tracing::info!("Запуск встроенного хост-сервера Remote-Ward...");
            self.launcher_ui.host_error = None;
            let host_cfg = host_server::HostConfig {
                bitrate_kbps: core_protocol::video_kbps(self.app_config.stream.bitrate_mbps),
                fps: self.app_config.stream.target_fps,
                preferred_codec: self.app_config.stream.preferred_codec,
                monitor_index: self.app_config.selected_monitor,
                clipboard: self.app_config.clipboard,
                clipboard_files: self.app_config.clipboard_files,
                file_transfer: self.app_config.file_transfer,
                auth_token: self.app_config.active_host_token(),
                video_port: self.app_config.host_video_port,
                bind_ip: match self.app_config.bind_address.parse() {
                    Ok(ip) => ip,
                    Err(_) => {
                        self.launcher_ui.host_error = Some("Некорректный адрес привязки".into());
                        return;
                    }
                },
                stun: self.app_config.stun,
                lan_discovery: self.app_config.lan_discovery,
                minimize_on_privacy_loss: self.app_config.minimize_on_privacy_loss,
                ..Default::default()
            };
            let host = Arc::new(host_server::RemoteWardHost::new(host_cfg));
            let host_clone = Arc::clone(&host);
            let error = Arc::new(parking_lot::Mutex::new(None));
            let task_error = Arc::clone(&error);
            let proxy = self.tray_proxy.clone();
            let task = tokio::spawn(async move {
                let service =
                    tokio::task::spawn_blocking(remote_ward_service::service_status).await;
                if !service.is_ok_and(|s| s.owns_host())
                    && host_clone.state().is_running.load(Ordering::Acquire)
                {
                    if let Err(e) = host_clone.run().await {
                        tracing::error!(error = %e, "Ошибка работы хост-сервера");
                        *task_error.lock() = Some(format!("Хост не запустился: {e}"));
                    }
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
        self.launcher_ui.devices.poll();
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
            None if self.launcher_ui.service.owns_host() => HostStatus::Service,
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
        self.launcher_ui.host_transfer = None;
        if let Some(ref h) = self.host_handle {
            let state = h.host.state();
            self.launcher_ui.host_transfer = state
                .transfer
                .lock()
                .clone()
                .filter(|t| t.session_id == state.session_id.load(Ordering::Acquire));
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
            self.teardown_session_keep_fullscreen("client_manual_reconnect", true);
            ar.trigger_now(Instant::now());
            self.auto_reconnect = Some((target, ar));
            return;
        }
        if self.session.is_some() {
            self.start_reconnect(
                "client_manual_reconnect",
                "Не удалось переподключиться к хосту.".into(),
            );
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
        self.launcher_ui.wake.cancel();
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
        if self.host_handle.is_some() {
            self.launcher_ui.error_message = Some("Сначала остановите встроенный хост.".into());
            return;
        }

        let Some(monitor) = self
            .window
            .as_ref()
            .and_then(|w| w.current_monitor().or_else(|| w.primary_monitor()))
        else {
            let err = "Не удалось определить монитор".to_string();
            if let Some((_, ref mut ar)) = self.auto_reconnect {
                if !ar.on_failure(Instant::now(), err.clone()) {
                    self.failed_session(err);
                }
            } else {
                self.failed_session(err);
            }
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
        self.connection_task = Some(tokio::spawn(async move {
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
        }));
    }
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
    use crate::launch_options::{parse_with_options, Launch};

    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut parsed = parse_with_options(raw_args.iter().cloned())?;
    let activate = matches!(&parsed.launch, Launch::Manual(_));
    let Some(instance) = tray::Instance::acquire(activate)? else {
        return Ok(());
    };
    let mut elevation_warning = None;
    let _instance = if !parsed.no_elevate && !crate::elevation::is_elevated() {
        let cwd = std::env::current_dir().ok();
        drop(instance);
        match crate::elevation::relaunch_elevated(&raw_args, cwd.as_deref()) {
            Ok(()) => {
                tracing::info!("Перезапуск Remote-Ward от имени администратора...");
                return Ok(());
            }
            Err(err) => {
                let message = match err {
                    crate::elevation::RelaunchError::Cancelled => {
                        "Запуск от имени администратора отменён. Окна с повышенными правами могут не реагировать на ввод.".to_owned()
                    }
                    crate::elevation::RelaunchError::Failed(details) => {
                        format!("Не удалось перезапустить Remote-Ward от имени администратора: {details}. Окна с повышенными правами могут не реагировать на ввод.")
                    }
                };
                tracing::warn!("{message}");
                elevation_warning = Some(message);
                match tray::Instance::acquire(activate)? {
                    Some(guard) => guard,
                    None => return Ok(()),
                }
            }
        }
    } else {
        instance
    };
    let combine_error = |primary: String, extra: Option<String>| match extra {
        Some(extra) => format!("{primary}\n{extra}"),
        None => primary,
    };
    if let Err(error) = windows_startup::migrate_legacy(&mut parsed.launch) {
        elevation_warning = Some(combine_error(error, elevation_warning));
    }
    match parsed.launch {
        Launch::Manual(host) => {
            let mut config = AppConfig::load().inspect_err(|_| {
                use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
                // Manual launches of the release build have no console.
                unsafe {
                    let _ = MessageBoxW(None, windows::core::w!("Не удалось открыть настройки Remote-Ward. Проверьте доступ к файлу в %APPDATA%\\Remote-Ward и войдите в ту учётную запись Windows, в которой сохраняли токены. Существующие данные не будут сброшены."), windows::core::w!("Remote-Ward"), MB_OK | MB_ICONERROR);
                }
            })?;
            if let Some(host) = host {
                let host = host.to_string_lossy();
                let host = host.trim();
                if !host.is_empty() {
                    config.record_ip(host);
                }
            }
            run_client_inner(config, false, elevation_warning)
        }
        Launch::Auto(dir) => {
            if let Err(error) = std::env::set_current_dir(&dir) {
                let exe = std::env::current_exe()?;
                let parent = exe.parent().ok_or("Не найдена папка приложения")?;
                std::env::set_current_dir(parent)?;
                return run_client_inner(
                    AppConfig::default(),
                    false,
                    Some(combine_error(
                        format!("Не удалось открыть папку настроек автозапуска: {error}"),
                        elevation_warning,
                    )),
                );
            }
            let config = AppConfig::load()?;
            if matches!(windows_startup::status(), Ok(Registration::Current)) {
                run_client_inner(config, true, elevation_warning)
            } else {
                run_client_inner(
                    config,
                    false,
                    Some(combine_error(
                        "Автозапуск для этой копии Remote-Ward не подтверждён. Хост не запускался."
                            .into(),
                        elevation_warning,
                    )),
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
    app.launcher_ui.service = remote_ward_service::service_status();
    let proxy = event_loop.create_proxy();
    let mut previous = app.launcher_ui.service;
    let watcher = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Ok(status) = tokio::task::spawn_blocking(remote_ward_service::service_status).await
            else {
                break;
            };
            if status != previous {
                if proxy.send_event(tray::Event::Service(status)).is_err() {
                    break;
                }
                previous = status;
            }
        }
    });
    let result = event_loop.run_app(&mut app);
    watcher.abort();
    result?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE};
    use winit::platform::windows::EventLoopBuilderExtWindows;

    #[test]
    fn lost_mic_timeout_disable_is_repeated_without_rolling_back_status() {
        let mut mic = Microphone::default();
        mic.advance();
        mic.pending = Some((true, Instant::now() - Duration::from_secs(6)));
        assert_eq!(mic.retry(Instant::now()), Some(false));
        assert_eq!(mic.reconcile(1, Some(true)), Some(false));
        assert_eq!(mic.generation, 2);
        assert_eq!(mic.reconcile(2, None), None);
        assert!(!mic.host_ready);
    }

    #[test]
    fn mic_rejects_late_duplicate_and_opposite_acknowledgements() {
        let mut mic = Microphone::default();
        let now = Instant::now();
        mic.pending = Some((true, now));
        assert_eq!(mic.retry(now), Some(true));
        assert_eq!(mic.retry(now + Duration::from_secs(5)), Some(false));
        assert!(mic.pending.is_none());
        assert!(!mic.accepts(mic.generation, true, false));
        mic.error = None;
        assert!(!mic.accepts(mic.generation, true, false));
        mic.pending = Some((true, Instant::now()));
        assert!(!mic.accepts(mic.generation - 1, true, false));
        assert!(mic.accepts(mic.generation, true, false));
        assert!(mic.accepts(mic.generation, false, true));
        assert!(!mic.accepts(mic.generation, false, false));
        mic.pending = Some((false, Instant::now()));
        assert!(!mic.accepts(mic.generation, true, false));
        assert!(mic.accepts(mic.generation, false, false));
        mic.pending = Some((true, Instant::now() - Duration::from_secs(6)));
        assert!(!mic.accepts(mic.generation, true, false));
    }

    #[test]
    fn launcher_keeps_connection_and_animation_cadence_but_sleeps_when_idle() {
        use std::time::Duration;
        for (connecting, requested, expected) in [
            (true, Duration::MAX, 16),
            (false, Duration::ZERO, 33),
            (false, Duration::from_millis(100), 100),
            (false, Duration::MAX, 250),
        ] {
            assert_eq!(
                super::launcher_wait(connecting, requested),
                Duration::from_millis(expected)
            );
        }
    }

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
        let (tx, mut rx) = InputSender::channel();
        let mut held = HeldMouseButtons::default();
        held.release(&tx);
        held.forward(&tx, MouseButton::Right, ButtonState::Released);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn focus_loss_releases_only_forwarded_buttons_once() {
        let (tx, mut rx) = InputSender::channel();
        let mut held = HeldMouseButtons::default();
        for button in [MouseButton::Left, MouseButton::X2] {
            held.forward(&tx, button, ButtonState::Pressed);
            assert_eq!(
                rx.try_recv().unwrap().1,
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
                rx.try_recv().unwrap().1,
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
    fn decode_order_drops_orphan_p_frames_without_buffering() {
        let now = Instant::now();
        let mut order = DecodeOrder::default();
        let orphan = core_transport::ReassembledFrame {
            frame_id: 5,
            is_keyframe: false,
            ..Default::default()
        };
        assert!(order.receive(orphan, now, |_| panic!("orphan P must not decode")));
        assert!(order.pending.is_empty());
        assert!(order.gap_since.is_none());
        assert!(order.last.is_none());
    }

    #[test]
    fn consecutive_gaps_use_the_oldest_still_blocked_frame() {
        let start = Instant::now();
        let mut order = DecodeOrder::default();
        let mut decoded = Vec::new();
        let budget = Duration::from_millis(12);
        for (id, ms) in [(0, 0), (2, 1), (4, 9), (1, 11), (5, 14), (3, 19)] {
            let at = start + Duration::from_millis(ms);
            assert!(!order.expire(at, budget, budget, false));
            assert!(!order.receive(
                core_transport::ReassembledFrame {
                    frame_id: id,
                    is_keyframe: id == 0,
                    ..Default::default()
                },
                at,
                |f| {
                    decoded.push(f.frame_id);
                    false
                }
            ));
            if ms == 14 {
                assert_eq!(order.gap_since, Some(start + Duration::from_millis(9)));
            }
        }
        assert_eq!(decoded, [0, 1, 2, 3, 4, 5]);
        assert!(order.gap_since.is_none());
    }

    #[test]
    fn shared_keyframe_cooldown_blocks_duplicate_requests() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let last = parking_lot::Mutex::new(None);
        let t = Instant::now();
        assert!(try_send_keyframe_request(
            &last,
            &tx,
            7,
            20_000,
            core_protocol::KeyframeReason::PacketLoss,
            t
        ));
        assert!(!try_send_keyframe_request(
            &last,
            &tx,
            7,
            20_000,
            core_protocol::KeyframeReason::DecoderReset,
            t + Duration::from_millis(10)
        ));
        assert!(try_send_keyframe_request(
            &last,
            &tx,
            7,
            20_000,
            core_protocol::KeyframeReason::DecoderReset,
            t + keyframe_request_cooldown(20_000)
        ));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cursor_state_resets_on_disconnect_and_gates_unnegotiated_updates() {
        let mut state = RemoteCursorState::default();
        let shape = DecodedCursorShape {
            shape_id: 42,
            width: 2,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 0,
            rgba: vec![255; 16],
        };
        assert!(!state.set_shape(shape.clone()));
        assert!(!state.set_pos(CursorPos {
            shape_id: 42,
            x: 10,
            y: 20,
            visible: true,
        }));
        assert!(state.render_snapshot().is_none());

        state.activate();
        assert!(state.set_pos(CursorPos {
            shape_id: 42,
            x: 10,
            y: 20,
            visible: true,
        }));
        assert!(state.render_snapshot().is_none());
        assert!(state.set_shape(shape));
        let (loaded, x, y) = state.render_snapshot().unwrap();
        assert_eq!((loaded.shape_id, x, y), (42, 10, 20));
        assert!(!state.set_pos(CursorPos {
            shape_id: 42,
            x: 10,
            y: 20,
            visible: true,
        }));
        assert!(state.set_pos(CursorPos {
            shape_id: 99,
            x: 10,
            y: 20,
            visible: true,
        }));
        assert!(state.render_snapshot().is_none());

        state.reset();
        assert!(!state.active);
        assert_eq!(state.revision, 0);
        assert!(state.shape.is_none());
        assert!(state.pos.is_none());
        assert!(state.render_snapshot().is_none());
    }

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
                video_port: 0,
                ..reply.clone()
            },
            core_protocol::ServerHello {
                protocol_version: 1,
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
                queued_at: Instant::now(),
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
        assert_eq!(q.decoded.load(Ordering::Relaxed), 3);
        assert_eq!(q.evicted.load(Ordering::Relaxed), 1);
        let mut drained = Vec::new();
        q.drain_into(&mut drained);
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].width, 2);
        assert_eq!(drained[1].width, 3);
    }

    #[test]
    fn whole_frame_reorder_through_packetizer() {
        for base in [100u32, u32::MAX - 1] {
            for size in [100, 2500] {
                for sequence in [[0, 1, 2], [0, 2, 1]] {
                    let mut r = core_transport::FrameReassembler::new(Duration::from_millis(50));
                    let mut order = DecodeOrder::default();
                    let mut actual = vec![];
                    let now = Instant::now();
                    for offset in sequence {
                        let id = base.wrapping_add(offset);
                        let packets = core_protocol::FramePacketizer::packetize_to_datagrams(
                            7,
                            id,
                            0,
                            offset == 0,
                            &vec![9; size],
                            1160,
                        );
                        for pkt in packets.iter().chain(&packets) {
                            if let Some(frame) = r.process_packet(pkt).unwrap() {
                                assert!(!order.receive(frame, now, |frame| {
                                    actual.push(frame.frame_id);
                                    false
                                }));
                            }
                        }
                    }
                    assert_eq!(actual, [base, base.wrapping_add(1), base.wrapping_add(2)]);
                    assert!(!order.expire(
                        now + Duration::from_millis(17),
                        decode_order_wait_budget(10_000),
                        decode_order_missing_budget(60),
                        false
                    ));
                }
            }
        }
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
                    repaired: false,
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
        assert!(order.expire(
            now + Duration::from_millis(51),
            Duration::from_millis(50),
            Duration::from_millis(16),
            true,
        ));
    }

    #[test]
    fn pipeline_reorder_burst_and_loss_recovery_without_queue_overflow() {
        use core_protocol::FramePacketizer;
        let mut reassembler = core_transport::FrameReassembler::new(Duration::from_millis(100));
        reassembler.set_expected_session_id(Some(7));
        let mut order = DecodeOrder::default();
        let raw_q = RawFrameQueue::new(RAW_FRAME_QUEUE_CAPACITY);
        let now = Instant::now();
        let mut need_idr = false;

        let make = |fid: u32, key: bool| {
            FramePacketizer::packetize_to_datagrams(
                7,
                fid,
                fid as u64 * 16_000,
                key,
                &[fid as u8; 16],
                8,
            )
        };

        // Frame 10 (IDR) arrives out of order (packet 1 before packet 0).
        let f10 = make(10, true);
        assert!(reassembler.process_packet(&f10[1]).unwrap().is_none());
        let done10 = reassembler.process_packet(&f10[0]).unwrap().unwrap();
        need_idr |= order.receive(done10, now, |frame| {
            raw_q.push(DecoderInput {
                recycle: None,
                frame,
                recovery_epoch: 0,
            })
        });
        assert!(!need_idr);

        // Frame 11 loses packet 0 initially (remains pending in FrameReassembler).
        let f11 = make(11, false);
        assert!(reassembler.process_packet(&f11[1]).unwrap().is_none());
        assert!(reassembler.is_frame_pending(11));

        // Frames 12..=16 arrive completely before frame 11 is repaired.
        for fid in 12..=16 {
            let pkts = make(fid, false);
            assert!(reassembler.process_packet(&pkts[1]).unwrap().is_none());
            let done = reassembler.process_packet(&pkts[0]).unwrap().unwrap();
            need_idr |= order.receive(done, now, |frame| {
                raw_q.push(DecoderInput {
                    recycle: None,
                    frame,
                    recovery_epoch: 0,
                })
            });
            assert!(!need_idr);
        }
        assert_eq!(order.next_expected(), Some(11));
        assert_eq!(order.pending.len(), 5);

        // Still within RTT-adapted wait budget when frame 11 is actively pending.
        assert!(!order.expire(
            now + Duration::from_millis(18),
            decode_order_wait_budget(5_000),
            decode_order_missing_budget(60),
            reassembler.is_frame_pending(11),
        ));

        // NACK retransmit delivers packet 0 of frame 11 -> flushes 11..=16 without overflowing RawFrameQueue.
        let done11 = reassembler.process_packet(&f11[0]).unwrap().unwrap();
        need_idr |= order.receive(done11, now, |frame| {
            raw_q.push(DecoderInput {
                recycle: None,
                frame,
                recovery_epoch: 0,
            })
        });
        assert!(!need_idr, "aligned queues must not overflow or request IDR");
        assert!(order.pending.is_empty());

        let mut decoded_ids = Vec::new();
        for _ in 0..7 {
            decoded_ids.push(raw_q.pop_blocking().unwrap().frame.frame_id);
        }
        assert_eq!(decoded_ids, [10, 11, 12, 13, 14, 15, 16]);
    }

    #[test]
    fn missing_frame_expires_faster_than_pending_and_adapts_to_rtt() {
        assert_eq!(decode_order_wait_budget(2_000), Duration::from_millis(20));
        assert_eq!(decode_order_wait_budget(10_000), Duration::from_millis(30));
        assert_eq!(decode_order_wait_budget(40_000), Duration::from_millis(50));
        assert_eq!(decode_order_missing_budget(60), Duration::from_millis(16));
        assert_eq!(decode_order_missing_budget(120), Duration::from_millis(12));
        assert_eq!(decode_order_missing_budget(30), Duration::from_millis(25));
        assert_eq!(keyframe_request_cooldown(5_000), Duration::from_millis(60));
        assert_eq!(
            keyframe_request_cooldown(40_000),
            Duration::from_millis(110)
        );
        assert_eq!(
            keyframe_request_cooldown(120_000),
            Duration::from_millis(200)
        );

        let mut order = DecodeOrder::default();
        let now = Instant::now();
        let frame = |id: u32, key: bool| core_transport::ReassembledFrame {
            frame_id: id,
            session_id: 1,
            timestamp_us: 0,
            data: vec![],
            repaired: false,
            is_keyframe: key,
        };
        assert!(!order.receive(frame(1, true), now, |_| false));
        assert!(!order.receive(frame(3, false), now, |_| false));
        let wait = decode_order_wait_budget(25_000); // 50 ms
        let miss = decode_order_missing_budget(60); // 16 ms
        assert!(!order.expire(now + Duration::from_millis(17), wait, miss, true));
        assert!(order.expire(now + Duration::from_millis(17), wait, miss, false));
    }
    #[test]
    fn compressed_buffers_return_on_decode_eviction_and_close() {
        let q = RawFrameQueue::new(1);
        let (tx, rx) = crossbeam_channel::bounded(4);
        let make = |key| DecoderInput {
            frame: core_transport::ReassembledFrame {
                is_keyframe: key,
                data: vec![0; 100],
                ..Default::default()
            },
            recovery_epoch: 0,
            recycle: Some(tx.clone()),
        };
        q.push(make(true));
        drop(q.pop_blocking());
        q.push(make(true));
        assert!(q.push(make(false)));
        q.push(make(true));
        q.close();
        assert_eq!(rx.len(), 4);
    }

    #[test]
    fn raw_frame_queue_clears_broken_chain_before_idr() {
        let q = RawFrameQueue::new(2);
        let make = |fid: u32, keyframe: bool| DecoderInput {
            recycle: None,
            frame: core_transport::ReassembledFrame {
                session_id: 1,
                frame_id: fid,
                timestamp_us: fid as u64,
                repaired: false,
                is_keyframe: keyframe,
                data: vec![fid as u8],
            },
            recovery_epoch: 0,
        };
        assert!(!q.push(make(1, false)));
        assert!(!q.push(make(2, false)));

        assert!(q.push(make(3, false)));
        assert!(!q.push(make(4, false)));
        assert!(q.state.lock().0.pop_front().is_none());
        assert!(!q.push(make(4, true)));
        let popped = q.pop_blocking().unwrap();
        assert_eq!(popped.frame.frame_id, 4);
        assert!(popped.frame.is_keyframe);
    }
}
