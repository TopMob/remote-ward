mod control;
mod desktop;
mod diagnostics;
mod discovery;
mod encoder_setup;
mod session;
pub(crate) mod supervisor;
use control::NackRequest;
use parking_lot::{Mutex, RwLock};
use session::*;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

use crate::virtual_display::VirtualDisplayManager;
use core_protocol::{
    ControlMessage, FramePacketizer, InputPacket, ServerHello, StreamSize, VideoCodec, CAP_CURSOR,
    MAX_CURSOR_COMPRESSED_BYTES, MAX_CURSOR_DIM, PROTOCOL_VERSION,
};
use core_transport::{CongestionConfig, CongestionController, PacedSender};
use host_capture::{CaptureBackend, CapturedCursorShape, CursorUpdate, ScreenCaptureSession};
use host_encode::{CaptureFrame, EncodeError, FrameInfo, Output, Pipeline, Settings};
use host_input::WindowsInputInjector;
type FrameCallback = host_capture::TimedBackendCallback;
const INITIAL_HOST_AUDIO_ENABLED: bool = true;

pub(crate) fn video_payload_kbps(wire_kbps: u32, fps: u32) -> u32 {
    const PAYLOAD: u64 = core_protocol::DEFAULT_MAX_PAYLOAD_SIZE as u64;
    const HEADER: u64 = (48 + core_protocol::DatagramHeader::SIZE + 24) as u64;
    const CONTROL_KBPS: u64 = 8;
    let tails = (u64::from(fps) * HEADER * 8).div_ceil(1000);
    let remaining = u64::from(wire_kbps).saturating_sub(CONTROL_KBPS + tails);
    (remaining * PAYLOAD / (PAYLOAD + HEADER)).max(1) as u32
}

pub struct HostConfig {
    pub bind_ip: std::net::IpAddr,
    pub stun: bool,
    pub lan_discovery: bool,
    pub minimize_on_privacy_loss: bool,
    pub clipboard: bool,
    pub clipboard_files: bool,
    pub file_transfer: bool,
    pub video_port: u16,
    pub control_port: u16,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub preferred_codec: VideoCodec,
    pub monitor_index: u32,
    pub auth_token: u64,
}

impl HostConfig {
    /// Разбирает токен аутентификации из строки (`0x`-hex, 16-символьный hex или десятичное `u64`).
    /// Нулевой токен и некорректные строки отклоняются (`None`).
    pub fn parse_auth_token_str(raw: &str) -> Option<u64> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        let parsed = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16).ok()?
        } else if trimmed.len() == 16 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            u64::from_str_radix(trimmed, 16).ok()?
        } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
            trimmed.parse::<u64>().ok()?
        } else if trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            u64::from_str_radix(trimmed, 16).ok()?
        } else {
            return None;
        };

        (parsed != 0).then_some(parsed)
    }

    /// Путь к конфигурации текущего пользователя.
    pub fn config_path() -> std::path::PathBuf {
        std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Remote-Ward")
            .join("remote_ward_config.json")
    }

    /// Определяет активный токен аутентификации хоста:
    /// 1) `REMOTE_WARD_TOKEN` из переменных окружения (16-символьный hex, `0x`-hex или десятичный, != 0);
    /// 2) host_auth_token из настроек пользователя
    /// 3) случайное ненулевое значение
    pub fn resolve_auth_token() -> u64 {
        let config_text = std::fs::read_to_string(Self::config_path()).ok();
        Self::resolve_auth_token_from(config_text.as_deref())
    }

    fn resolve_auth_token_from(config_text: Option<&str>) -> u64 {
        if let Some(token) = Self::env_auth_token() {
            return token;
        }

        if let Some(content) = config_text {
            if let Some(token) = parse_auth_token_from_json(content) {
                return token;
            }
        }

        Self::new_auth_token()
    }

    pub fn env_auth_token() -> Option<u64> {
        std::env::var("REMOTE_WARD_TOKEN")
            .ok()
            .and_then(|value| Self::parse_auth_token_str(&value))
    }

    pub fn new_auth_token() -> u64 {
        generate_nonzero_random_u64()
            .expect("Критическая ошибка CSPRNG: не удалось сгенерировать auth_token хоста")
    }
}

impl HostConfig {
    pub fn standalone() -> anyhow::Result<Self> {
        let text = match std::fs::read_to_string(Self::config_path()) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut config = Self {
            lan_discovery: true,
            clipboard_files: std::env::var("REMOTE_WARD_CLIPBOARD_FILES").as_deref() == Ok("1"),
            clipboard: std::env::var("REMOTE_WARD_CLIPBOARD").as_deref() == Ok("1"),
            ..Self::isolated(Self::resolve_auth_token_from(text.as_deref()))
        };
        if let Some(text) = text {
            config.read_network_settings(&text)?;
            crate::credentials::migrate(&Self::config_path(), &text)?;
        }
        Ok(config)
    }

    fn read_network_settings(&mut self, text: &str) -> anyhow::Result<()> {
        let mut fields: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text)?;
        if let Some(port) = fields.remove("host_video_port") {
            self.video_port = serde_json::from_value(port)?;
        }
        if let Some(ip) = fields.remove("bind_address") {
            self.bind_ip = serde_json::from_value(ip)?;
        }
        if let Some(stun) = fields.remove("stun") {
            self.stun = serde_json::from_value(stun)?;
        }
        if let Some(lan) = fields.remove("lan_discovery") {
            self.lan_discovery = serde_json::from_value(lan)?;
        }
        if let Some(value) = fields.remove("minimize_on_privacy_loss") {
            self.minimize_on_privacy_loss = serde_json::from_value(value)?;
        }
        Ok(())
    }
}

impl HostConfig {
    pub fn service() -> anyhow::Result<Self> {
        let token = crate::credentials::service_access(
            &remote_ward_service::installation()?.join("access.bin"),
        )?;
        Ok(Self::isolated(token))
    }

    fn isolated(auth_token: u64) -> Self {
        Self {
            bind_ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
            stun: false,
            lan_discovery: false,
            minimize_on_privacy_loss: false,
            video_port: core_protocol::default_video_port(),
            control_port: 48001,
            bitrate_kbps: 45_000, // 45 Мбит/с для кристальной четкости в динамике без "мыла"
            fps: 60,
            preferred_codec: VideoCodec::H264, // H.264 по умолчанию для гарантированной аппаратной совместимости
            monitor_index: 0,
            clipboard_files: false,
            file_transfer: false,
            clipboard: false,
            auth_token,
        }
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            lan_discovery: true,
            clipboard_files: std::env::var("REMOTE_WARD_CLIPBOARD_FILES").as_deref() == Ok("1"),
            clipboard: std::env::var("REMOTE_WARD_CLIPBOARD").as_deref() == Ok("1"),
            ..Self::isolated(Self::resolve_auth_token())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecvErrorAction {
    Continue,
    AuthDrop,
    Backoff,
    Stop,
}

pub(super) fn classify_recv_error(err: &std::io::Error) -> RecvErrorAction {
    use std::io::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    ) {
        return RecvErrorAction::Continue;
    }
    if err.kind() == ErrorKind::InvalidData {
        return RecvErrorAction::AuthDrop;
    }
    // Fatal Winsock handle errors: WSAEINVAL (10022), WSAENOTSOCK (10038), WSAESHUTDOWN (10058).
    if matches!(err.raw_os_error(), Some(10022 | 10038 | 10058)) {
        return RecvErrorAction::Stop;
    }
    RecvErrorAction::Backoff
}

#[derive(Default)]
pub(super) struct RecvErrorLimiter {
    consecutive_auth: u32,
    consecutive_backoff: u32,
    last_log: Option<Instant>,
    suppressed: u32,
}

impl RecvErrorLimiter {
    pub(super) fn on_ok(&mut self) {
        self.consecutive_auth = 0;
        self.consecutive_backoff = 0;
    }

    pub(super) fn on_error(
        &mut self,
        err: &std::io::Error,
        now: Instant,
    ) -> (RecvErrorAction, Duration, Option<u32>) {
        let action = classify_recv_error(err);
        let delay = match action {
            RecvErrorAction::Continue => Duration::ZERO,
            RecvErrorAction::AuthDrop => {
                self.consecutive_auth = self.consecutive_auth.saturating_add(1);
                if self.consecutive_auth >= 8 {
                    Duration::from_millis(1)
                } else {
                    Duration::ZERO
                }
            }
            RecvErrorAction::Backoff => {
                self.consecutive_backoff = self.consecutive_backoff.saturating_add(1);
                let ms = (20u64
                    .saturating_mul(1u64 << self.consecutive_backoff.saturating_sub(1).min(3)))
                .min(100);
                Duration::from_millis(ms)
            }
            RecvErrorAction::Stop => Duration::ZERO,
        };
        let should_log = matches!(action, RecvErrorAction::Stop)
            || (action != RecvErrorAction::Continue
                && self.last_log.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= Duration::from_secs(5)
                }));
        let log_suppressed = if should_log {
            self.last_log = Some(now);
            Some(std::mem::take(&mut self.suppressed))
        } else {
            if action != RecvErrorAction::Continue {
                self.suppressed = self.suppressed.saturating_add(1);
            }
            None
        };
        (action, delay, log_suppressed)
    }
}

struct StartupGuard {
    is_running: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    threads: Vec<std::thread::JoinHandle<()>>,
    active: bool,
}

impl StartupGuard {
    fn new(is_running: Arc<AtomicBool>, tasks: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self {
            is_running,
            tasks,
            threads: Vec::new(),
            active: true,
        }
    }

    fn take_parts(
        mut self,
    ) -> (
        Vec<tokio::task::JoinHandle<()>>,
        Vec<std::thread::JoinHandle<()>>,
    ) {
        self.active = false;
        (
            std::mem::take(&mut self.tasks),
            std::mem::take(&mut self.threads),
        )
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.is_running.store(false, Ordering::SeqCst);
        for task in self.tasks.drain(..) {
            task.abort();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn bind_exclusive(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Socket, Type};
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::*;
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, None)?;
    // SAFETY: socket owns a valid Winsock handle and the option value is a BOOL.
    unsafe {
        if setsockopt(
            SOCKET(socket.as_raw_socket() as usize),
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&1i32.to_ne_bytes()),
        ) == SOCKET_ERROR
        {
            return Err(std::io::Error::from_raw_os_error(WSAGetLastError().0));
        }
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

pub(super) const MIN_CURSOR_STATE_INTERVAL: Duration = Duration::from_millis(8);

#[derive(Default)]
pub(super) struct CursorStreamState {
    session_id: u64,
    last_shape_id: Option<u64>,
    last_state: Option<(i32, i32, bool)>,
    last_state_sent_at: Option<Instant>,
    fallback_baked: bool,
    pending_shape: Option<(u64, CapturedCursorShape)>,
    pending_state: Option<(u64, i32, i32, bool)>,
    pending_hide: Option<(u64, u64, i32, i32)>,
}

impl CursorStreamState {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn reset_for_session(&mut self, session_id: u64) {
        if self.session_id != session_id {
            *self = Self {
                session_id,
                ..Self::default()
            };
        }
    }

    pub(super) fn reset_keep_fallback(&mut self, session_id: u64) {
        let fallback_baked = self.session_id == session_id && self.fallback_baked;
        *self = Self {
            session_id,
            fallback_baked,
            ..Self::default()
        };
    }

    pub(super) fn is_fallback_baked(&self, session_id: u64) -> bool {
        self.session_id == session_id && self.fallback_baked
    }

    pub(super) fn queue_update(&mut self, session_id: u64, update: CursorUpdate) -> bool {
        if session_id == 0 {
            return false;
        }
        self.reset_for_session(session_id);
        if self.fallback_baked {
            return false;
        }
        if let Some(shape) = update.shape {
            self.pending_shape = Some((session_id, shape));
        }
        self.pending_state = Some((session_id, update.x, update.y, update.visible));
        true
    }

    fn queue_hide_locked(&mut self, session_id: u64) {
        if self.session_id != session_id {
            return;
        }
        if let (Some(shape_id), Some((x, y, true))) = (self.last_shape_id, self.last_state) {
            if shape_id != 0 {
                self.pending_hide = Some((session_id, shape_id, x, y));
            }
        }
        self.last_shape_id = None;
        self.last_state = None;
        self.last_state_sent_at = None;
        self.pending_shape = None;
        self.pending_state = None;
    }

    pub(super) fn trigger_baked_fallback(&mut self, session_id: u64) -> bool {
        if session_id == 0 {
            return false;
        }
        self.reset_for_session(session_id);
        self.fallback_baked = true;
        self.queue_hide_locked(session_id);
        self.pending_hide.is_some()
    }

    pub(super) fn queue_hide_if_visible(&mut self, session_id: u64) -> bool {
        if session_id == 0 || self.session_id != session_id {
            return false;
        }
        self.queue_hide_locked(session_id);
        self.pending_hide.is_some()
    }

    pub(super) fn take_hide(&mut self, active_sid: u64) -> Option<ControlMessage> {
        let (sid, shape_id, x, y) = self.pending_hide.take()?;
        if sid == 0 || sid != active_sid || shape_id == 0 {
            return None;
        }
        Some(ControlMessage::CursorState {
            session_id: sid,
            shape_id,
            x,
            y,
            visible: false,
        })
    }

    pub(super) fn take_pending_shape(&mut self, active_sid: u64) -> Option<CapturedCursorShape> {
        let (sid, shape) = self.pending_shape.take()?;
        if active_sid == 0 || sid != active_sid || self.fallback_baked {
            return None;
        }
        self.reset_for_session(active_sid);
        if self.last_shape_id == Some(shape.shape_id) {
            return None;
        }
        Some(shape)
    }

    pub(super) fn commit_shape_sent(&mut self, active_sid: u64, shape_id: u64) {
        if active_sid != 0 && shape_id != 0 && self.session_id == active_sid && !self.fallback_baked
        {
            self.last_shape_id = Some(shape_id);
            self.last_state = None;
        }
    }

    pub(super) fn take_pending_state(
        &mut self,
        active_sid: u64,
        now: Instant,
    ) -> (Option<ControlMessage>, Option<Duration>) {
        let Some((sid, x, y, visible)) = self.pending_state.take() else {
            return (None, None);
        };
        if active_sid == 0
            || sid != active_sid
            || self.session_id != active_sid
            || self.fallback_baked
        {
            return (None, None);
        }
        let Some(shape_id) = self.last_shape_id.filter(|&id| id != 0) else {
            self.pending_state = Some((sid, x, y, visible));
            return (None, None);
        };
        if self.last_state == Some((x, y, visible)) {
            return (None, None);
        }
        let visibility_changed = self
            .last_state
            .is_none_or(|(_, _, prev_vis)| prev_vis != visible);
        if !visibility_changed {
            if let Some(prev_at) = self.last_state_sent_at {
                let elapsed = now.saturating_duration_since(prev_at);
                if elapsed < MIN_CURSOR_STATE_INTERVAL {
                    self.pending_state = Some((sid, x, y, visible));
                    return (None, Some(MIN_CURSOR_STATE_INTERVAL - elapsed));
                }
            }
        }
        (
            Some(ControlMessage::CursorState {
                session_id: sid,
                shape_id,
                x,
                y,
                visible,
            }),
            None,
        )
    }

    pub(super) fn commit_state_sent(
        &mut self,
        active_sid: u64,
        x: i32,
        y: i32,
        visible: bool,
        now: Instant,
    ) {
        if active_sid != 0 && self.session_id == active_sid && !self.fallback_baked {
            self.last_state = Some((x, y, visible));
            self.last_state_sent_at = Some(now);
        }
    }
}

pub(super) fn negotiate_cursor_cap(dxgi_usable: bool, offered_bits: u32) -> u32 {
    if dxgi_usable {
        offered_bits & CAP_CURSOR
    } else {
        0
    }
}

pub(super) fn negotiate_session_caps(
    existing: Option<(u64, u32)>,
    active_sid: u64,
    offered_bits: u32,
    allow_transfer: bool,
    dxgi_usable: bool,
    start_transfer: impl FnOnce() -> bool,
) -> (u32, bool, bool) {
    let mut agreed = match existing {
        Some((sid, bits)) if sid == active_sid => bits,
        _ => 0,
    };
    let mut started_transfer = false;
    if (agreed & core_protocol::CAP_FILES) == 0
        && core_protocol::transfer::negotiate(allow_transfer, offered_bits) != 0
        && start_transfer()
    {
        agreed |= core_protocol::CAP_FILES;
        started_transfer = true;
    }
    let enabled_cursor =
        (agreed & CAP_CURSOR) == 0 && negotiate_cursor_cap(dxgi_usable, offered_bits) != 0;
    if enabled_cursor {
        agreed |= CAP_CURSOR;
    }
    (agreed, started_transfer, enabled_cursor)
}

pub(super) fn compress_cursor_shape(
    session_id: u64,
    shape: &CapturedCursorShape,
) -> Option<ControlMessage> {
    if session_id == 0 || shape.shape_id == 0 {
        return None;
    }
    if !(1..=MAX_CURSOR_DIM).contains(&shape.width)
        || !(1..=MAX_CURSOR_DIM).contains(&shape.height)
        || shape.hotspot_x >= shape.width
        || shape.hotspot_y >= shape.height
    {
        return None;
    }
    let expected_len = usize::from(shape.width)
        .checked_mul(usize::from(shape.height))?
        .checked_mul(4)?;
    if shape.rgba.len() != expected_len {
        return None;
    }
    let rgba_zstd = zstd::bulk::compress(&shape.rgba, 1).ok()?;
    if rgba_zstd.is_empty() || rgba_zstd.len() > MAX_CURSOR_COMPRESSED_BYTES {
        return None;
    }
    let msg = ControlMessage::CursorShape {
        session_id,
        shape_id: shape.shape_id,
        width: shape.width,
        height: shape.height,
        hotspot_x: shape.hotspot_x,
        hotspot_y: shape.hotspot_y,
        rgba_zstd,
    };
    msg.validate().ok()?;
    msg.to_packet().ok()?;
    Some(msg)
}

#[derive(Debug, Clone, Copy)]
pub struct PrivacyDisplayRequest {
    pub session_id: u64,
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
}

pub struct ServerState {
    diagnostics: Option<diagnostics::Counters>,
    pub client_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    pub client_control_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    pub public_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    last_held_input: Mutex<Option<Instant>>,
    pub last_client_activity: Arc<parking_lot::Mutex<Instant>>,
    pub session_lifecycle_lock: Arc<Mutex<()>>,
    pub session_id: Arc<AtomicU64>,
    pub force_keyframe: Arc<AtomicBool>,
    pub selected_codec: Arc<RwLock<VideoCodec>>,
    pub is_running: Arc<AtomicBool>,
    pub capture_primed: AtomicBool,
    pub frame_counter: Arc<AtomicU64>,
    pub initial_bitrate_kbps: u32,
    clipboard_rate: Mutex<(u64, u32)>,
    pub target_bitrate_kbps: Arc<AtomicU32>,
    pub target_fps: Arc<AtomicU32>,
    stream_ceiling: RwLock<StreamSize>,
    capture_us: AtomicU32,
    encode_us: AtomicU32,
    pub stream_size: Arc<RwLock<StreamSize>>,
    pub display_width: Arc<AtomicU32>,
    pub display_height: Arc<AtomicU32>,
    pub target_monitor_index: Arc<AtomicU32>,
    pub local_cursor_enabled: Arc<AtomicBool>,
    pub(super) capture_backend_dxgi: AtomicBool,
    pub(super) cursor_cap_session: AtomicU64,
    pub(super) separate_cursor_flag: Arc<AtomicBool>,
    pub(super) cursor_notify: Arc<tokio::sync::Notify>,
    pub(super) cursor_stream: Mutex<CursorStreamState>,
    pub host_audio_enabled: Arc<AtomicBool>,
    pub restore_failed: AtomicBool,
    session_lost: AtomicBool,
    reconnect_until: Mutex<Option<Instant>>,
    pub privacy_display_enabled: Arc<AtomicBool>,
    pub privacy_request: Arc<Mutex<Option<PrivacyDisplayRequest>>>,
    pub privacy_notify: Arc<tokio::sync::Notify>,
    pub keyframe_notify: Arc<tokio::sync::Notify>,
    pub virtual_mic: Arc<Mutex<Option<crate::mic_output::VirtualMicPlayer>>>,
    pub video_packets_sent_window: AtomicU32,
    audio_packets_sent_window: AtomicU32,
    audio_send_errors_window: AtomicU32,
    pub congestion: Arc<RwLock<CongestionController>>,
    pub transfer: Mutex<Option<crate::transfer::Handle>>,
}

impl ServerState {
    const RECONNECT_GRACE: Duration = Duration::from_secs(15);

    fn note_disconnect_locked(&self, reason: Option<&str>, now: Instant) {
        let reconnect = matches!(
            reason,
            None | Some("client_manual_reconnect" | "client_auto_reconnect")
        );
        self.session_lost.store(
            reconnect || reason == Some("client_session_lost"),
            Ordering::Release,
        );
        *self.reconnect_until.lock() = reconnect.then_some(now + Self::RECONNECT_GRACE);
    }

    fn reconnect_pending(&self, now: Instant) -> bool {
        self.reconnect_until.lock().is_some_and(|until| now < until)
    }

    fn idle_cleanup_due_locked(&self, now: Instant) -> bool {
        self.session_id.load(Ordering::Acquire) == 0 && !self.reconnect_pending(now)
    }

    pub(super) fn sync_separate_cursor_locked(&self) {
        let sid = self.session_id.load(Ordering::Acquire);
        let eligible = sid != 0
            && self.is_running.load(Ordering::Acquire)
            && self.cursor_cap_session.load(Ordering::Acquire) == sid
            && self.capture_backend_dxgi.load(Ordering::Acquire)
            && !self.local_cursor_enabled.load(Ordering::Acquire)
            && !self.cursor_stream.lock().is_fallback_baked(sid);
        self.separate_cursor_flag.store(eligible, Ordering::Release);
    }

    pub(super) fn cursor_eligible(&self, active_sid: u64) -> bool {
        active_sid != 0
            && self.is_running.load(Ordering::Acquire)
            && self.session_id.load(Ordering::Acquire) == active_sid
            && self.cursor_cap_session.load(Ordering::Acquire) == active_sid
            && self.capture_backend_dxgi.load(Ordering::Acquire)
            && !self.local_cursor_enabled.load(Ordering::Acquire)
            && !self.cursor_stream.lock().is_fallback_baked(active_sid)
    }

    pub(super) fn reset_cursor_session_locked(&self) {
        self.cursor_cap_session.store(0, Ordering::Release);
        self.separate_cursor_flag.store(false, Ordering::Release);
        self.cursor_stream.lock().reset();
        self.cursor_notify.notify_one();
    }

    pub(super) fn set_capture_backend_locked(&self, backend: Option<CaptureBackend>) {
        let next_dxgi = backend == Some(CaptureBackend::Dxgi);
        let prev_dxgi = self.capture_backend_dxgi.swap(next_dxgi, Ordering::AcqRel);
        let sid = self.session_id.load(Ordering::Acquire);
        let mut notify = false;
        if prev_dxgi
            && !next_dxgi
            && sid != 0
            && self.cursor_cap_session.load(Ordering::Acquire) == sid
            && !self.local_cursor_enabled.load(Ordering::Acquire)
        {
            notify = self.cursor_stream.lock().queue_hide_if_visible(sid);
        }
        self.sync_separate_cursor_locked();
        if notify {
            self.cursor_notify.notify_one();
        }
    }

    pub(super) fn set_capture_backend(&self, backend: Option<CaptureBackend>) {
        let _guard = self.session_lifecycle_lock.lock();
        self.set_capture_backend_locked(backend);
    }

    pub(super) fn enable_cursor_capability(&self, active_sid: u64) -> bool {
        let _guard = self.session_lifecycle_lock.lock();
        if active_sid == 0
            || !self.is_running.load(Ordering::Acquire)
            || self.session_id.load(Ordering::Acquire) != active_sid
            || !self.capture_backend_dxgi.load(Ordering::Acquire)
        {
            return false;
        }
        let mut cursor = self.cursor_stream.lock();
        cursor.reset_for_session(active_sid);
        if cursor.is_fallback_baked(active_sid) {
            return false;
        }
        drop(cursor);
        self.cursor_cap_session.store(active_sid, Ordering::Release);
        self.sync_separate_cursor_locked();
        self.cursor_notify.notify_one();
        true
    }

    pub(super) fn trigger_cursor_fallback_baked(&self, active_sid: u64) {
        let notify = {
            let _guard = self.session_lifecycle_lock.lock();
            if active_sid == 0 || self.session_id.load(Ordering::Acquire) != active_sid {
                false
            } else {
                let queued_hide = self.cursor_stream.lock().trigger_baked_fallback(active_sid);
                self.sync_separate_cursor_locked();
                queued_hide
            }
        };
        if notify {
            self.cursor_notify.notify_one();
        }
    }
}

pub struct RemoteWardHost {
    config: HostConfig,
    state: Arc<ServerState>,
    input_injector: Arc<WindowsInputInjector>,
}

impl RemoteWardHost {
    pub fn new(config: HostConfig) -> Self {
        let mut config = config;
        config.fps = clamp_target_fps(config.fps);
        config.bitrate_kbps = config
            .bitrate_kbps
            .clamp(core_protocol::MIN_VIDEO_KBPS, core_protocol::MAX_VIDEO_KBPS);
        let initial_bitrate = config.bitrate_kbps;
        let cc_config = CongestionConfig {
            initial_bitrate_kbps: initial_bitrate,
            max_bitrate_kbps: initial_bitrate,
            ..Default::default()
        };
        let congestion = Arc::new(RwLock::new(CongestionController::new(cc_config)));

        let state = Arc::new(ServerState {
            diagnostics: std::env::var_os("REMOTE_WARD_BENCH_DIR")
                .map(|_| diagnostics::Counters::default()),
            client_endpoint: Arc::new(RwLock::new(None)),
            client_control_endpoint: Arc::new(RwLock::new(None)),
            public_endpoint: Arc::new(RwLock::new(None)),
            last_held_input: Mutex::new(None),
            last_client_activity: Arc::new(Mutex::new(Instant::now())),
            session_lifecycle_lock: Arc::new(Mutex::new(())),
            session_id: Arc::new(AtomicU64::new(0)),
            force_keyframe: Arc::new(AtomicBool::new(true)),
            selected_codec: Arc::new(RwLock::new(config.preferred_codec)),
            is_running: Arc::new(AtomicBool::new(true)),
            capture_primed: AtomicBool::new(false),
            frame_counter: Arc::new(AtomicU64::new(0)),
            initial_bitrate_kbps: initial_bitrate,
            clipboard_rate: Mutex::new((0, 0)),
            target_bitrate_kbps: Arc::new(AtomicU32::new(initial_bitrate)),
            target_fps: Arc::new(AtomicU32::new(config.fps)),
            stream_ceiling: Default::default(),
            capture_us: AtomicU32::new(0),
            encode_us: AtomicU32::new(0),
            stream_size: Default::default(),
            display_width: Arc::new(AtomicU32::new(0)),
            display_height: Arc::new(AtomicU32::new(0)),
            target_monitor_index: Arc::new(AtomicU32::new(config.monitor_index)),
            local_cursor_enabled: Arc::new(AtomicBool::new(false)),
            capture_backend_dxgi: AtomicBool::new(false),
            cursor_cap_session: AtomicU64::new(0),
            separate_cursor_flag: Arc::new(AtomicBool::new(false)),
            cursor_notify: Arc::new(tokio::sync::Notify::new()),
            cursor_stream: Mutex::new(CursorStreamState::default()),
            host_audio_enabled: Arc::new(AtomicBool::new(INITIAL_HOST_AUDIO_ENABLED)),
            restore_failed: AtomicBool::new(false),
            session_lost: AtomicBool::new(false),
            reconnect_until: Mutex::new(None),
            privacy_display_enabled: Arc::new(AtomicBool::new(false)),
            privacy_request: Arc::new(Mutex::new(None)),
            privacy_notify: Arc::new(tokio::sync::Notify::new()),
            keyframe_notify: Arc::new(tokio::sync::Notify::new()),
            virtual_mic: Arc::new(Mutex::new(None)),
            video_packets_sent_window: AtomicU32::new(0),
            audio_packets_sent_window: AtomicU32::new(0),
            audio_send_errors_window: AtomicU32::new(0),
            congestion,
            transfer: Mutex::new(None),
        });

        let input_injector = Arc::new(WindowsInputInjector::new());

        Self {
            config,
            state,
            input_injector,
        }
    }

    /// Получить состояние сервера
    pub fn state(&self) -> Arc<ServerState> {
        Arc::clone(&self.state)
    }

    /// Получить инжектор ввода
    pub fn input_injector(&self) -> Arc<WindowsInputInjector> {
        Arc::clone(&self.input_injector)
    }

    /// Получить конфигурацию сервера
    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    /// Остановка сервера
    pub fn stop(&self) {
        self.state.is_running.store(false, Ordering::Relaxed);
        self.state.privacy_notify.notify_one();
    }

    /// Запуск управляющего и потокового сервера
    pub async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let gpu_name = tokio::task::spawn_blocking(host_capture::DxgiCapturer::enumerate_adapters)
            .await
            .ok()
            .and_then(|res| res.ok())
            .and_then(|mut list| list.drain(..).next().map(|a| a.description))
            .unwrap_or_else(|| "GPU".to_string());

        tracing::info!("============================================================");
        tracing::info!(
            "       ЗАПУСК СЕРВЕРА REMOTE-WARD НА ХОСТЕ ({})       ",
            gpu_name
        );
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            protocol = PROTOCOL_VERSION,
            access_configured = self.config.auth_token != 0,
            "host build"
        );
        tracing::info!("============================================================");
        if self.config.auth_token == 0 {
            tracing::warn!(
                "auth_token хоста равен 0 — все входящие ClientHello будут отклонены до задания ненулевого токена"
            );
        }

        if self.config.video_port != 0 && self.config.video_port == self.config.control_port {
            return Err("Для видео и управления нужны разные UDP-порты".into());
        }
        // 1. Создаем сокет для управления и ввода с оптимизацией буферов и QoS DSCP
        let control = bind_exclusive((self.config.bind_ip, self.config.control_port).into())?;
        control.set_nonblocking(true)?;
        let control_socket = Arc::new(UdpSocket::from_std(control)?);
        let video_socket_raw =
            bind_exclusive((self.config.bind_ip, self.config.video_port).into())?;
        let video_port = video_socket_raw.local_addr()?.port();
        let _console = crate::virtual_display::ConsoleGuard::install()
            .map_err(|e| tracing::debug!(%e,"console handler unavailable"))
            .ok();
        tokio::task::spawn_blocking(crate::virtual_display::recover_orphan).await??;
        core_transport::optimize_udp_socket(&control_socket);
        tracing::info!(
            "Управляющий сокет (Control & Input) слушает на порту {} с QoS DSCP 34",
            self.config.control_port
        );

        let (stun_tx_id, stun_task, discovery_task) =
            self.discovery(&control_socket, gpu_name, video_port);
        let mut startup_guard = StartupGuard::new(
            Arc::clone(&self.state.is_running),
            vec![stun_task, discovery_task],
        );
        // 2. Создаем сокет для видеопотока с отключенным SIO_UDP_CONNRESET, буферами 4 МБ и QoS DSCP 34 (AF41)
        let _ = video_socket_raw.set_read_timeout(Some(Duration::from_millis(200)));
        core_transport::optimize_std_udp_socket(&video_socket_raw);
        let control_socket = Arc::new(core_transport::secure::Control::server(control_socket));
        let video_socket = control_socket.media(video_socket_raw);
        tracing::info!(
            "Видеосокет (UDP Stream) открыт на порту {} с SIO_UDP_CONNRESET=off, буфером 4 МБ и QoS DSCP 34 (AF41)",
            video_port
        );

        // Фоновый поток сопряжения видеоканала (Hole Punch / NAT traversal)
        let hole_punch_thread = {
            let video_socket_punch = Arc::clone(&video_socket);
            let state_punch = Arc::clone(&self.state);
            std::thread::Builder::new()
                .name("hole-punch".into())
                .spawn(move || {
                    let mut audio_rx = crate::audio::AudioRx::default();
                    let mut punch_buf = [0u8; 2048];
                    let mut short_wait = false;
                    let mut err_limiter = RecvErrorLimiter::default();
                    while state_punch.is_running.load(Ordering::Relaxed) {
                        if let Some(sid) = audio_rx.pending_session() {
                            let writer = {
                                let mic = state_punch.virtual_mic.lock();
                                mic.as_ref()
                                    .filter(|_| sid == state_punch.session_id.load(Ordering::Acquire))
                                    .map(|m| m.writer())
                            };
                            if let Some(writer) = writer {
                                audio_rx.flush_due(Instant::now(), |pcm| writer.queue_pcm(pcm));
                            } else {
                                audio_rx = Default::default();
                            }
                        }
                        let pending = audio_rx.pending_session().is_some();
                        if pending != short_wait
                            && video_socket_punch
                                .set_read_timeout(Duration::from_millis(if pending { 5 } else { 200 }))
                                .is_ok()
                        {
                            short_wait = pending;
                        }

                        let (len, src) = match video_socket_punch.recv_from(&mut punch_buf) {
                            Ok(packet) => {
                                err_limiter.on_ok();
                                packet
                            }
                            Err(err) => {
                                let (action, delay, suppressed) =
                                    err_limiter.on_error(&err, Instant::now());
                                if let Some(count) = suppressed {
                                    match action {
                                        RecvErrorAction::Stop => {
                                            tracing::error!(
                                                %err,
                                                suppressed = count,
                                                "Критический сбой видеосокета, остановка потока hole-punch"
                                            );
                                            break;
                                        }
                                        RecvErrorAction::Backoff => {
                                            tracing::warn!(
                                                %err,
                                                suppressed = count,
                                                "Ошибка приёма на видеосокете, пауза перед повтором"
                                            );
                                        }
                                        RecvErrorAction::AuthDrop => {
                                            tracing::debug!(
                                                %err,
                                                suppressed = count,
                                                "Отклонён недостоверный UDP-пакет на видеосокете"
                                            );
                                        }
                                        RecvErrorAction::Continue => {}
                                    }
                                }
                                if !delay.is_zero() {
                                    std::thread::sleep(delay);
                                }
                                continue;
                            }
                        };
                        if len >= core_protocol::DatagramHeader::SIZE {
                            if let Ok((hdr, payload)) =
                                core_protocol::DatagramHeader::parse(&punch_buf[..len])
                            {
                                if hdr.flags & core_protocol::flags::HOLE_PUNCH != 0 {
                                    let expected_sid =
                                        state_punch.session_id.load(Ordering::SeqCst);
                                    let ctrl_endpoint =
                                        *state_punch.client_control_endpoint.read();
                                    if should_accept_hole_punch(
                                        expected_sid,
                                        hdr.get_session_id(),
                                        ctrl_endpoint,
                                        src,
                                    ) {
                                        let paired = {
                                            let mut endpoint = state_punch.client_endpoint.write();
                                            // Повторная проверка под write-локом защищает от гонки с Disconnect/Watchdog
                                            if state_punch.session_id.load(Ordering::SeqCst)
                                                == expected_sid
                                                && endpoint.as_ref() != Some(&src)
                                            {
                                                *endpoint = Some(src);
                                                state_punch
                                                    .force_keyframe
                                                    .store(true, Ordering::SeqCst);
                                                true
                                            } else {
                                                false
                                            }
                                        };
                                        if paired {
                                            state_punch.keyframe_notify.notify_one();
                                            tracing::info!(
                                                "Видеосокет хоста успешно сопряжен с клиентом: {} (получен HOLE_PUNCH session: {})!",
                                                src,
                                                hdr.get_session_id()
                                            );
                                        }
                                    }
                                } else if matches!(
                                    hdr.get_channel(),
                                    Ok(core_protocol::ChannelId::AudioClientToHost)
                                ) {
                                    let expected_sid =
                                        state_punch.session_id.load(Ordering::Acquire);
                                    if expected_sid != 0 && hdr.get_session_id() == expected_sid {
                                        let media_ep = *state_punch.client_endpoint.read();
                                        let ctrl_ep = *state_punch.client_control_endpoint.read();
                                        if is_exact_endpoint(media_ep, src)
                                            || should_accept_hole_punch(
                                                expected_sid,
                                                hdr.get_session_id(),
                                                ctrl_ep,
                                                src,
                                            )
                                        {
                                            let writer = {
                                                let mic = state_punch.virtual_mic.lock();
                                                if state_punch.session_id.load(Ordering::Acquire)
                                                    == expected_sid
                                                {
                                                    mic.as_ref().map(|m| m.writer())
                                                } else {
                                                    None
                                                }
                                            };
                                            if let Some(writer) = writer {
                                                audio_rx.receive(hdr, payload, |pcm| {
                                                    writer.queue_pcm(pcm)
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                })?
        };
        startup_guard.threads.push(hole_punch_thread);

        let bounded = std::env::var("REMOTE_WARD_PACING").as_deref() != Ok("legacy");
        let paced_sender = Arc::new(
            PacedSender::new(Arc::clone(&video_socket), self.config.fps)
                .with_bounded_bursts(bounded),
        );

        // Выделенный поток с ограниченной очередью для ретрансмита NACK, чтобы блокирующие
        // UDP send_to не останавливали воркеры асинхронного рантайма Tokio

        let (nack_tx, mut nack_rx) = tokio::sync::mpsc::channel::<NackRequest>(64);
        let nack_thread = {
            let is_running_nack = Arc::clone(&self.state.is_running);
            let paced_sender_nack = Arc::clone(&paced_sender);
            let nack_owner = self.state.clone();
            std::thread::Builder::new()
                .name("nack-retransmit".into())
                .spawn(move || {
                    while is_running_nack.load(Ordering::Relaxed) {
                        match nack_rx.blocking_recv() {
                            Some(req) => {
                                let active = || {
                                    nack_owner.is_running.load(Ordering::Acquire)
                                        && nack_owner.session_id.load(Ordering::Acquire)
                                            == req.session_id
                                        && *nack_owner.client_endpoint.read()
                                            == Some(req.target_addr)
                                        && req.queued.elapsed() < Duration::from_millis(50)
                                };
                                if !active() {
                                    continue;
                                }
                                let count = paced_sender_nack.retransmit_while(
                                    req.frame_id,
                                    &req.missing_indices,
                                    req.target_addr,
                                    nack_owner.host_audio_enabled.load(Ordering::Relaxed),
                                    active,
                                );
                                tracing::trace!(
                                    "[NACK] Повторно отправлено {} пакетов для кадра #{}",
                                    count,
                                    req.frame_id
                                );
                            }
                            None => break,
                        }
                    }
                })?
        };
        startup_guard.threads.push(nack_thread);
        let (mut tasks, mut threads) = startup_guard.take_parts();
        let discovery_task = tasks.pop().expect("discovery task");
        let stun_task = tasks.pop().expect("stun task");
        let nack_thread = threads.pop().expect("nack thread");
        let hole_punch_thread = threads.pop().expect("hole punch thread");

        let video = Arc::new(Mutex::new(Pipeline::default()));
        let (control_task, watchdog_task) = self.start_control(
            &control_socket,
            &video,
            &paced_sender,
            nack_tx,
            stun_tx_id,
            video_port,
        );
        self.supervise(supervisor::Runtime {
            control_socket,
            video_socket,
            video,
            paced_sender,
            tasks: [stun_task, discovery_task, control_task, watchdog_task],
            threads: [hole_punch_thread, nack_thread],
        })
        .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_settings_are_isolated() {
        let cfg = HostConfig::isolated(42);
        assert_eq!(cfg.auth_token, 42);
        assert_eq!((cfg.video_port, cfg.control_port), (48000, 48001));
        assert!(!cfg.clipboard && !cfg.clipboard_files && !cfg.file_transfer);
        assert!(!cfg.stun && !cfg.lan_discovery && !cfg.minimize_on_privacy_loss);
    }

    #[test]
    fn service_ports_are_exclusive_and_released() {
        let first = bind_exclusive("0.0.0.0:0".parse().unwrap()).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], first.local_addr().unwrap().port()));
        assert!(bind_exclusive(addr).is_err());
        drop(first);
        bind_exclusive(addr).unwrap();
    }

    #[test]
    #[ignore = "requires an active desktop and NVIDIA NVENC"]
    fn test_wgc_nvenc_pipeline() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::Duration;

        let encoded_count = Arc::new(AtomicU32::new(0));
        let ec = Arc::clone(&encoded_count);

        let encoder = Mutex::new(Pipeline::default());
        let output: Output = Arc::new(move |unit| {
            if !unit.bytes.is_empty() {
                ec.fetch_add(1, Ordering::SeqCst);
            }
            true
        });
        let session = host_capture::WgcCaptureSession::start(move |tex, dev, w, h| {
            // SAFETY: WGC owns both pointers during the callback.
            let frame = unsafe { CaptureFrame::borrow(&tex, &dev, (w, h), true)? };
            let settings = Settings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_kbps: 20000,
            };
            encoder.lock().submit(
                &frame,
                FrameInfo {
                    session_id: 1,
                    timestamp_us: 0,
                    refresh: false,
                    settings,
                },
                &output,
            )?;
            Ok(())
        });

        match session {
            Ok(mut s) => {
                std::thread::sleep(Duration::from_millis(1500));
                let count = encoded_count.load(Ordering::SeqCst);
                println!("Frames successfully encoded by NVENC in 1.5s: {}", count);
                s.stop();
                assert!(count > 0, "no encoded frames");
            }
            Err(e) => {
                panic!("Capture session start failed: {:?}", e);
            }
        }
    }

    #[test]
    fn scaled_input_reaches_every_monitor_corner() {
        for (w, h) in [(1920, 1080), (3440, 1440), (1080, 1920), (320, 240)] {
            let (cw, ch) = StreamSize::P540.fit((w, h));
            for (coded, source) in [(cw, w), (ch, h)] {
                assert_eq!(source_pixel(0, coded, source), 0);
                assert_eq!(source_pixel(coded - 1, coded, source), source - 1);
                assert_eq!(source_pixel(u32::MAX, coded, source), source - 1);
            }
        }
    }

    #[test]
    fn failed_preparation_never_publishes_a_session() {
        let state = RemoteWardHost::new(HostConfig {
            auth_token: 42,
            ..HostConfig::default()
        })
        .state();
        let slot = Mutex::new(Pipeline::default());
        let mut h = core_protocol::ClientHello {
            client_token: 42,
            ..Default::default()
        };
        let src = SocketAddr::from(([127, 0, 0, 1], 8080));
        assert_eq!(
            prepare_session(
                &state,
                &slot,
                &h,
                src,
                (42, 0, || true),
                60,
                (Some(2000), StreamSize::Native)
            )
            .err(),
            Some("waiting for capture device")
        );
        for invalid_rate in [0, 999, 100_001, u32::MAX] {
            assert_eq!(
                prepare_session(
                    &state,
                    &slot,
                    &h,
                    src,
                    (42, 0, || true),
                    60,
                    (Some(invalid_rate), StreamSize::Native)
                )
                .err(),
                Some("invalid video rate")
            );
        }
        assert_eq!(
            prepare_session(
                &state,
                &slot,
                &h,
                src,
                (42, 99, || true),
                60,
                (None, StreamSize::Native)
            )
            .err(),
            Some("expired handshake")
        );
        for version in [2, u32::from(PROTOCOL_VERSION) + 1] {
            h.protocol_version = version;
            assert_eq!(
                prepare_session(
                    &state,
                    &slot,
                    &h,
                    src,
                    (42, 0, || true),
                    60,
                    (Some(2000), StreamSize::Native)
                )
                .err(),
                Some("incompatible protocol")
            );
        }
        assert_eq!(state.session_id.load(Ordering::Acquire), 0);
        assert!(state.client_endpoint.read().is_none());
        assert!(state.client_control_endpoint.read().is_none());
    }

    #[test]
    fn prepare_session_accepts_clamped_negotiated_fps() {
        let state = RemoteWardHost::new(HostConfig {
            auth_token: 42,
            ..HostConfig::default()
        })
        .state();
        let slot = Mutex::new(Pipeline::default());
        let src = SocketAddr::from(([127, 0, 0, 1], 8080));
        // Out-of-range client FPS (240 / 10) is clamped by negotiate_client_fps to 144 / 15
        // and must NOT be rejected with "invalid frame rate" by prepare_session.
        for requested in [240u32, 10u32] {
            let clamped = negotiate_client_fps(requested, 60);
            let h = core_protocol::ClientHello {
                client_token: 42,
                target_fps: requested,
                ..Default::default()
            };
            assert_eq!(
                prepare_session(
                    &state,
                    &slot,
                    &h,
                    src,
                    (42, 0, || true),
                    clamped,
                    (Some(10_000), StreamSize::Native)
                )
                .err(),
                Some("waiting for capture device"),
                "clamped FPS {} (from {}) should pass FPS validation",
                clamped,
                requested
            );
        }
        // Invalid un-clamped FPS passed directly is still rejected.
        let h = core_protocol::ClientHello {
            client_token: 42,
            target_fps: 60,
            ..Default::default()
        };
        assert_eq!(
            prepare_session(
                &state,
                &slot,
                &h,
                src,
                (42, 0, || true),
                5,
                (Some(10_000), StreamSize::Native)
            )
            .err(),
            Some("invalid frame rate")
        );
    }

    #[test]
    fn codec_selection_requires_both_peers() {
        let mut h = core_protocol::ClientHello {
            preferred_codec: Some(VideoCodec::HEVC),
            supported_codecs: vec![VideoCodec::HEVC, VideoCodec::H264],
            ..Default::default()
        };
        let mut attempts = Vec::new();
        assert_eq!(
            select_codec(&h, |c| {
                attempts.push(c);
                c == VideoCodec::H264
            }),
            Some(VideoCodec::H264)
        );
        assert_eq!(attempts, h.supported_codecs);
        h.supported_codecs.truncate(1);
        assert_eq!(select_codec(&h, |c| c == VideoCodec::H264), None);
        h.supported_codecs.clear();
        assert_eq!(select_codec(&h, |_| panic!("unadvertised codec")), None);
    }

    #[test]
    fn ping_only_answers_for_the_current_session_and_endpoint() {
        let host = RemoteWardHost::new(HostConfig {
            auth_token: 42,
            ..HostConfig::default()
        });
        let state = host.state();
        let addr = "127.0.0.1:31000".parse().unwrap();
        let other_port = "127.0.0.1:31001".parse().unwrap();
        *state.client_control_endpoint.write() = Some(addr);
        state.session_id.store(10, Ordering::Release);
        assert!(matches!(
            active_pong(&state, addr, 10, 4, 17),
            Some(ControlMessage::Pong {
                session_id: 10,
                sequence: 4,
                send_timestamp_us: 17
            })
        ));
        assert!(active_pong(&state, other_port, 10, 4, 17).is_none());
        assert!(active_pong(&state, addr, 9, 4, 17).is_none());
        assert!(active_pong(&state, addr, 0, 4, 17).is_none());
        host.stop();
        assert_eq!(retire_for_shutdown(&state), Some((10, addr)));
        assert!(active_pong(&state, addr, 10, 4, 17).is_none());
        assert_eq!(retire_for_shutdown(&state), None);
    }

    #[test]
    fn test_parse_auth_token_str() {
        assert_eq!(HostConfig::parse_auth_token_str(""), None);
        assert_eq!(HostConfig::parse_auth_token_str("   "), None);
        assert_eq!(HostConfig::parse_auth_token_str("0"), None);
        assert_eq!(HostConfig::parse_auth_token_str("0x0"), None);
        assert_eq!(HostConfig::parse_auth_token_str("0000000000000000"), None);
        assert_eq!(HostConfig::parse_auth_token_str("not-a-token"), None);

        assert_eq!(
            HostConfig::parse_auth_token_str("0123456789abcdef"),
            Some(0x0123_4567_89ab_cdef)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("0123456789ABCDEF"),
            Some(0x0123_4567_89ab_cdef)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("1234567890123456"),
            Some(0x1234_5678_9012_3456)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("0xdeadbeef"),
            Some(0xdead_beef)
        );
        assert_eq!(HostConfig::parse_auth_token_str("42"), Some(42));
        assert_eq!(
            HostConfig::parse_auth_token_str("18446744073709551615"),
            Some(u64::MAX)
        );
    }

    #[test]
    fn standalone_respects_launcher_network_settings() {
        let mut config = HostConfig::default();
        config
            .read_network_settings(
                r#"{"bind_address":"127.0.0.1","stun":true,"lan_discovery":false,"minimize_on_privacy_loss":true}"#,
            )
            .unwrap();
        assert!(config.minimize_on_privacy_loss);
        assert!(config.bind_ip.is_loopback() && config.stun && !config.lan_discovery);
        assert!(config
            .read_network_settings(r#"{"bind_address":"invalid"}"#)
            .is_err());
    }

    #[test]
    fn test_parse_auth_token_from_json() {
        assert_eq!(
            parse_auth_token_from_json(r#"{"last_host_ip":"127.0.0.1","auth_token": 123456789}"#),
            Some(123_456_789)
        );
        assert_eq!(
            parse_auth_token_from_json(r#"{"auth_token": "0123456789abcdef"}"#),
            Some(0x0123_4567_89ab_cdef)
        );
        assert_eq!(parse_auth_token_from_json(r#"{"auth_token": 0}"#), None);
        assert_eq!(
            parse_auth_token_from_json(r#"{"note": "\"auth_token\": 999", "target_fps": 60}"#),
            None
        );
        assert_eq!(
            parse_auth_token_from_json(r#"{"note": "auth_token", "auth_token": 777}"#),
            Some(777)
        );
    }

    #[test]
    fn test_constant_time_eq_u64() {
        assert!(constant_time_eq_u64(0, 0));
        assert!(constant_time_eq_u64(
            0xdead_beef_cafe_babe,
            0xdead_beef_cafe_babe
        ));
        assert!(!constant_time_eq_u64(
            0xdead_beef_cafe_babe,
            0xdead_beef_cafe_babf
        ));
        assert!(!constant_time_eq_u64(0x8000_0000_0000_0000, 0));
        assert!(!constant_time_eq_u64(1, 0));
    }

    #[test]
    fn test_generate_nonzero_random_u64() {
        let a = generate_nonzero_random_u64().expect("csprng should succeed");
        let b = generate_nonzero_random_u64().expect("csprng should succeed");
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn test_should_accept_hole_punch() {
        let ctrl: SocketAddr = "192.168.1.10:50001".parse().unwrap();
        let same_ip_video: SocketAddr = "192.168.1.10:50002".parse().unwrap();
        let other_ip: SocketAddr = "192.168.1.99:50002".parse().unwrap();

        // Без активной сессии или без control endpoint — всегда отказ
        assert!(!should_accept_hole_punch(0, 0, None, same_ip_video));
        assert!(!should_accept_hole_punch(0, 123, Some(ctrl), same_ip_video));
        assert!(!should_accept_hole_punch(123, 123, None, same_ip_video));

        // Неверный session_id или чужой IP — отказ
        assert!(!should_accept_hole_punch(
            123,
            456,
            Some(ctrl),
            same_ip_video
        ));
        assert!(!should_accept_hole_punch(123, 123, Some(ctrl), other_ip));

        // Точное совпадение session_id != 0 и IP активного клиента — допуск
        assert!(should_accept_hole_punch(
            123,
            123,
            Some(ctrl),
            same_ip_video
        ));
    }

    #[test]
    fn test_should_accept_client_hello_and_exact_endpoints() {
        let client_a: SocketAddr = "192.168.1.10:50001".parse().unwrap();
        let client_a_other_port: SocketAddr = "192.168.1.10:50002".parse().unwrap();
        let client_b: SocketAddr = "192.168.1.20:50001".parse().unwrap();
        let token = 0xfeed_face_cafe_1234u64;

        // Нулевой ожидаемый токен или нулевой/неверный клиентский токен — всегда отказ
        assert!(should_accept_client_hello(0, 0, None, client_a, Duration::from_secs(10)).is_err());
        assert!(
            should_accept_client_hello(token, 0, None, client_a, Duration::from_secs(10)).is_err()
        );
        assert!(should_accept_client_hello(
            token,
            token ^ 1,
            None,
            client_a,
            Duration::from_secs(10)
        )
        .is_err());

        // Валидный токен при отсутствии активной сессии — допуск
        assert!(should_accept_client_hello(
            token,
            token,
            None,
            client_a,
            Duration::from_millis(100)
        )
        .is_ok());

        // Повтор ClientHello с того же точного SocketAddr — допуск
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_a,
            Duration::from_millis(100)
        )
        .is_ok());

        // Другой порт на том же IP или другой IP при живой сессии — отказ
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_a_other_port,
            Duration::from_millis(500)
        )
        .is_err());
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_b,
            Duration::from_millis(500)
        )
        .is_err());

        // После таймаута перехвата (> HOST_SESSION_EXPIRE_MS) — допуск нового клиента с валидным токеном
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_b,
            SESSION_TAKEOVER_TIMEOUT
        )
        .is_err());
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_b,
            SESSION_TAKEOVER_TIMEOUT + Duration::from_millis(500)
        )
        .is_ok());

        // Строгая проверка exact SocketAddr для input/control
        assert!(is_exact_endpoint(Some(client_a), client_a));
        assert!(!is_exact_endpoint(Some(client_a), client_a_other_port));
        assert!(!is_exact_endpoint(Some(client_a), client_b));
        assert!(!is_exact_endpoint(None, client_a));
    }

    #[test]
    fn reconnect_holds_only_video_resources_until_the_deadline() {
        let state = RemoteWardHost::new(HostConfig::default()).state();
        let now = Instant::now();
        let deadline = now + ServerState::RECONNECT_GRACE;
        let ep = "127.0.0.1:41032".parse().unwrap();
        for reason in ["client_manual_reconnect", "client_auto_reconnect"] {
            state.session_id.store(17, Ordering::Release);
            *state.client_endpoint.write() = Some(ep);
            *state.client_control_endpoint.write() = Some(ep);
            state.privacy_display_enabled.store(true, Ordering::Release);
            assert!(retire_session(&state, 17, None, || {
                state.note_disconnect_locked(Some(reason), now);
            }));
            assert_eq!(state.session_id.load(Ordering::Acquire), 0);
            assert!(state.client_endpoint.read().is_none());
            assert!(state.client_control_endpoint.read().is_none());
            assert!(state.privacy_display_enabled.load(Ordering::Acquire));
            assert!(!state.idle_cleanup_due_locked(deadline - Duration::from_millis(1)));
            assert!(state.idle_cleanup_due_locked(deadline));
            assert!(!retire_session(&state, 17, None, || panic!(
                "duplicate disconnect"
            )));
            state.session_id.store(18, Ordering::Release);
            assert!(!state.idle_cleanup_due_locked(deadline));
            assert!(retire_session(&state, 18, None, || {
                state.note_disconnect_locked(Some("client_disconnected"), now);
            }));
            assert!(state.idle_cleanup_due_locked(now));
            assert!(!state.session_lost.load(Ordering::Acquire));
        }
    }

    #[test]
    fn test_watchdog_expire_session_atomic_prevents_toctou() {
        let host = RemoteWardHost::new(HostConfig {
            auth_token: 42,
            ..Default::default()
        });
        let state = host.state();
        let ep_old: SocketAddr = "192.168.1.50:50000".parse().unwrap();
        let ep_new: SocketAddr = "192.168.1.60:50001".parse().unwrap();

        // 1. Симулируем устаревшую сессию (активность > 2000 мс назад)
        state.session_id.store(111, Ordering::SeqCst);
        *state.client_endpoint.write() = Some(ep_old);
        *state.client_control_endpoint.write() = Some(ep_old);
        *state.last_client_activity.lock() = Instant::now() - Duration::from_millis(2500);

        // Снимок старого sid, затем конкурентный ClientHello успевает обновить сессию на 222
        let stale_snapshot = state.session_id.load(Ordering::Acquire);
        {
            let _guard = state.session_lifecycle_lock.lock();
            state.session_id.store(222, Ordering::SeqCst);
            *state.client_endpoint.write() = Some(ep_new);
            *state.client_control_endpoint.write() = Some(ep_new);
            *state.last_client_activity.lock() = Instant::now();
        }

        // Watchdog со старым снимком 111 НЕ должен сбросить свежую сессию 222
        assert!(!retire_session(
            &state,
            stale_snapshot,
            Some(Duration::from_millis(2000)),
            || panic!("stale timeout released current inputs"),
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 222);
        assert_eq!(*state.client_endpoint.read(), Some(ep_new));
        assert_eq!(*state.client_control_endpoint.read(), Some(ep_new));

        // Даже если last_client_activity снова устареет, снимок 111 не пройдёт compare_exchange против 222
        *state.last_client_activity.lock() = Instant::now() - Duration::from_millis(2500);
        assert!(!retire_session(
            &state,
            stale_snapshot,
            Some(Duration::from_millis(2000)),
            || panic!("stale timeout released current inputs"),
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 222);

        // А с актуальным снимком 222 и истекшей активностью сессия корректно завершается
        assert!(!state.session_lost.load(Ordering::Acquire));
        let current_snapshot = state.session_id.load(Ordering::Acquire);
        assert!(retire_session(
            &state,
            current_snapshot,
            Some(Duration::from_millis(2000)),
            || assert!(state.session_lifecycle_lock.try_lock().is_none()),
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 0);
        assert!(state.session_lost.load(Ordering::Acquire));
        assert!(state.reconnect_pending(Instant::now()));
        assert_eq!(*state.client_endpoint.read(), None);
        assert_eq!(*state.client_control_endpoint.read(), None);
    }

    #[test]
    fn test_negotiate_client_fps_and_clamp() {
        assert_eq!(negotiate_client_fps(144, 60), 144);
        assert_eq!(negotiate_client_fps(240, 60), 144);
        assert_eq!(negotiate_client_fps(120, 60), 120);
        assert_eq!(negotiate_client_fps(90, 60), 90);
        assert_eq!(negotiate_client_fps(15, 60), 15);
        assert_eq!(negotiate_client_fps(0, 60), 60);
        assert_eq!(negotiate_client_fps(0, 10), 15);
        assert_eq!(clamp_target_fps(144), 144);
        assert_eq!(clamp_target_fps(10), 15);
    }

    #[test]
    fn recv_error_classifier_backs_off_and_stops_on_dead_socket() {
        use std::io::{Error, ErrorKind};
        let mut limiter = RecvErrorLimiter::default();
        let now = Instant::now();
        assert_eq!(
            classify_recv_error(&Error::from(ErrorKind::WouldBlock)),
            RecvErrorAction::Continue
        );
        assert_eq!(
            classify_recv_error(&Error::from(ErrorKind::TimedOut)),
            RecvErrorAction::Continue
        );
        assert_eq!(
            classify_recv_error(&Error::from(ErrorKind::Interrupted)),
            RecvErrorAction::Continue
        );
        assert_eq!(
            classify_recv_error(&Error::from_raw_os_error(10038)),
            RecvErrorAction::Stop
        );
        assert_eq!(
            classify_recv_error(&Error::from_raw_os_error(10058)),
            RecvErrorAction::Stop
        );
        assert_eq!(
            classify_recv_error(&Error::from_raw_os_error(10022)),
            RecvErrorAction::Stop
        );
        let auth = Error::from(ErrorKind::InvalidData);
        let (a0, d0, l0) = limiter.on_error(&auth, now);
        assert_eq!(
            (a0, d0, l0),
            (RecvErrorAction::AuthDrop, Duration::ZERO, Some(0))
        );
        let mut last_delay = Duration::ZERO;
        let mut logged = 0;
        for i in 1..10 {
            let (_, d, l) = limiter.on_error(&auth, now + Duration::from_millis(i));
            last_delay = d;
            if l.is_some() {
                logged += 1;
            }
        }
        assert_eq!(last_delay, Duration::from_millis(1));
        assert_eq!(logged, 0);
        limiter.on_ok();
        let (_, d_reset, _) = limiter.on_error(&auth, now + Duration::from_secs(6));
        assert_eq!(d_reset, Duration::ZERO);
        let (b, bd, _) = limiter.on_error(
            &Error::from_raw_os_error(10050),
            now + Duration::from_secs(12),
        );
        assert_eq!(b, RecvErrorAction::Backoff);
        assert!(bd >= Duration::from_millis(20));
    }

    #[test]
    fn resolve_auth_token_uses_provided_config_text_without_rereading() {
        if HostConfig::env_auth_token().is_none() {
            assert_eq!(
                HostConfig::resolve_auth_token_from(Some(r#"{"host_auth_token": 987654}"#)),
                987_654
            );
        }
    }

    #[test]
    fn test_reset_session_congestion_restores_initial_bitrate_and_ceiling() {
        let host = RemoteWardHost::new(HostConfig {
            auth_token: 42,
            bitrate_kbps: 35_000,
            ..Default::default()
        });
        let state = host.state();

        {
            let mut cc = state.congestion.write();
            cc.set_bitrate_ceiling(12_000);
            cc.set_target_bitrate(12_000);
            cc.update_feedback(4_000, 0.0);
        }
        state.target_bitrate_kbps.store(12_000, Ordering::SeqCst);

        for rate in [1_000, 2_000, 5_000, 8_000, 10_000, 60_000, 100_000] {
            state
                .audio_packets_sent_window
                .store(100, Ordering::Relaxed);
            state.audio_send_errors_window.store(2, Ordering::Relaxed);
            start_congestion(&state, rate, rate);
            assert_eq!(state.audio_packets_sent_window.load(Ordering::Relaxed), 0);
            assert_eq!(state.audio_send_errors_window.load(Ordering::Relaxed), 0);
            assert_eq!(state.target_bitrate_kbps.load(Ordering::SeqCst), rate);
            let mut cc = state.congestion.write();
            assert_eq!(cc.update_feedback(4_000, 0.0), rate);
        }
        reset_session_congestion(&state);

        assert_eq!(state.target_bitrate_kbps.load(Ordering::SeqCst), 35_000);
        let cc = state.congestion.read();
        assert_eq!(cc.current_bitrate_kbps(), 35_000);
        assert_eq!(cc.min_rtt_us(), None);
    }

    fn make_test_cursor_shape(
        shape_id: u64,
        width: u16,
        height: u16,
        fill: u8,
    ) -> CapturedCursorShape {
        CapturedCursorShape {
            shape_id,
            width,
            height,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![fill; usize::from(width) * usize::from(height) * 4],
        }
    }

    fn make_incompressible_cursor_shape(shape_id: u64) -> CapturedCursorShape {
        let len = usize::from(MAX_CURSOR_DIM) * usize::from(MAX_CURSOR_DIM) * 4;
        let mut rgba = vec![0u8; len];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for chunk in rgba.chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            chunk.copy_from_slice(&x.to_le_bytes());
        }
        CapturedCursorShape {
            shape_id,
            width: MAX_CURSOR_DIM,
            height: MAX_CURSOR_DIM,
            hotspot_x: 1,
            hotspot_y: 1,
            rgba,
        }
    }

    #[test]
    fn cursor_capability_intersection_and_per_bit_merge() {
        let files = core_protocol::CAP_FILES;
        assert_eq!(negotiate_cursor_cap(false, u32::MAX), 0);
        assert_eq!(negotiate_cursor_cap(true, files), 0);
        assert_eq!(negotiate_cursor_cap(true, files | CAP_CURSOR), CAP_CURSOR);

        let mut starts = 0;
        let (bits, started_transfer, enabled_cursor) =
            negotiate_session_caps(None, 7, files, true, true, || {
                starts += 1;
                true
            });
        assert_eq!(
            (bits, started_transfer, enabled_cursor, starts),
            (files, true, false, 1)
        );

        let (bits, started_transfer, enabled_cursor) =
            negotiate_session_caps(Some((7, bits)), 7, files | CAP_CURSOR, true, true, || {
                starts += 1;
                true
            });
        assert_eq!(
            (bits, started_transfer, enabled_cursor, starts),
            (files | CAP_CURSOR, false, true, 1)
        );

        let (bits, started_transfer, enabled_cursor) =
            negotiate_session_caps(Some((7, bits)), 7, files | CAP_CURSOR, true, false, || {
                starts += 1;
                true
            });
        assert_eq!(
            (bits, started_transfer, enabled_cursor, starts),
            (files | CAP_CURSOR, false, false, 1)
        );

        let (bits, started_transfer, enabled_cursor) =
            negotiate_session_caps(Some((7, bits)), 8, CAP_CURSOR, true, false, || {
                starts += 1;
                true
            });
        assert_eq!(
            (bits, started_transfer, enabled_cursor, starts),
            (0, false, false, 1)
        );

        let (bits, started_transfer, enabled_cursor) = negotiate_session_caps(
            Some((7, files | CAP_CURSOR)),
            9,
            CAP_CURSOR,
            true,
            true,
            || {
                starts += 1;
                true
            },
        );
        assert_eq!(
            (bits, started_transfer, enabled_cursor, starts),
            (CAP_CURSOR, false, true, 1)
        );
    }

    #[test]
    fn cursor_shape_compression_caches_and_falls_back_when_oversized() {
        let shape = make_test_cursor_shape(0x11, 32, 32, 0x7f);
        let msg = compress_cursor_shape(7, &shape).expect("small uniform shape must compress");
        match msg {
            ControlMessage::CursorShape {
                session_id,
                shape_id,
                width,
                height,
                rgba_zstd,
                ..
            } => {
                assert_eq!((session_id, shape_id, width, height), (7, 0x11, 32, 32));
                assert!(!rgba_zstd.is_empty() && rgba_zstd.len() <= MAX_CURSOR_COMPRESSED_BYTES);
            }
            other => panic!("unexpected message: {other:?}"),
        }

        assert!(compress_cursor_shape(0, &shape).is_none());
        let mut bad = shape.clone();
        bad.shape_id = 0;
        assert!(compress_cursor_shape(7, &bad).is_none());
        let mut bad = shape.clone();
        bad.hotspot_x = bad.width;
        assert!(compress_cursor_shape(7, &bad).is_none());
        let mut bad = shape.clone();
        bad.rgba.pop();
        assert!(compress_cursor_shape(7, &bad).is_none());

        let oversized = make_incompressible_cursor_shape(0x22);
        assert!(compress_cursor_shape(7, &oversized).is_none());

        let state = RemoteWardHost::new(HostConfig::default()).state();
        state.session_id.store(7, Ordering::Release);
        state.set_capture_backend(Some(CaptureBackend::Dxgi));
        assert!(state.enable_cursor_capability(7));
        assert!(state.separate_cursor_flag.load(Ordering::Acquire));

        let mut stream = state.cursor_stream.lock();
        assert!(stream.queue_update(
            7,
            CursorUpdate {
                shape: Some(shape.clone()),
                x: 10,
                y: 20,
                visible: true,
            }
        ));
        assert!(stream.take_pending_shape(7).is_some());
        stream.commit_shape_sent(7, shape.shape_id);
        let (state_msg, wait) = stream.take_pending_state(7, Instant::now());
        assert!(wait.is_none());
        assert!(matches!(
            state_msg,
            Some(ControlMessage::CursorState {
                session_id: 7,
                shape_id: 0x11,
                x: 10,
                y: 20,
                visible: true,
            })
        ));
        stream.commit_state_sent(7, 10, 20, true, Instant::now());

        assert!(stream.queue_update(
            7,
            CursorUpdate {
                shape: Some(shape),
                x: 11,
                y: 21,
                visible: true,
            }
        ));
        assert!(stream.take_pending_shape(7).is_none());
        drop(stream);

        state.trigger_cursor_fallback_baked(7);
        assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
        assert!(!state.cursor_eligible(7));
        let hide = state.cursor_stream.lock().take_hide(7);
        assert!(matches!(
            hide,
            Some(ControlMessage::CursorState {
                session_id: 7,
                shape_id: 0x11,
                x: 10,
                y: 20,
                visible: false,
            })
        ));
        assert!(!state.enable_cursor_capability(7));

        let state_empty = RemoteWardHost::new(HostConfig::default()).state();
        state_empty.session_id.store(9, Ordering::Release);
        state_empty.set_capture_backend(Some(CaptureBackend::Dxgi));
        assert!(state_empty.enable_cursor_capability(9));
        state_empty.trigger_cursor_fallback_baked(9);
        assert!(!state_empty.separate_cursor_flag.load(Ordering::Acquire));
        assert!(state_empty.cursor_stream.lock().take_hide(9).is_none());
    }

    #[test]
    fn cursor_state_requires_nonzero_shape_id_and_coalesces_moves() {
        let mut stream = CursorStreamState::default();
        let t0 = Instant::now();
        assert!(stream.queue_update(
            5,
            CursorUpdate {
                shape: None,
                x: 1,
                y: 2,
                visible: true,
            }
        ));
        let (msg, wait) = stream.take_pending_state(5, t0);
        assert!(msg.is_none() && wait.is_none());

        stream.commit_shape_sent(5, 0);
        let (msg, wait) = stream.take_pending_state(5, t0);
        assert!(msg.is_none() && wait.is_none());

        let shape = make_test_cursor_shape(0x99, 8, 8, 0x10);
        assert!(stream.queue_update(
            5,
            CursorUpdate {
                shape: Some(shape),
                x: 10,
                y: 20,
                visible: true,
            }
        ));
        let taken = stream.take_pending_shape(5).expect("shape pending");
        assert_eq!(taken.shape_id, 0x99);
        stream.commit_shape_sent(5, 0x99);

        let (msg, wait) = stream.take_pending_state(5, t0);
        assert!(wait.is_none());
        assert!(matches!(
            msg,
            Some(ControlMessage::CursorState {
                session_id: 5,
                shape_id: 0x99,
                x: 10,
                y: 20,
                visible: true,
            })
        ));
        stream.commit_state_sent(5, 10, 20, true, t0);

        for (x, y) in [(12, 22), (30, 40)] {
            assert!(stream.queue_update(
                5,
                CursorUpdate {
                    shape: None,
                    x,
                    y,
                    visible: true,
                }
            ));
        }
        let (msg, wait) = stream.take_pending_state(5, t0 + Duration::from_millis(2));
        assert!(msg.is_none());
        assert_eq!(wait, Some(Duration::from_millis(6)));

        let (msg, wait) = stream.take_pending_state(5, t0 + MIN_CURSOR_STATE_INTERVAL);
        assert!(wait.is_none());
        assert!(matches!(
            msg,
            Some(ControlMessage::CursorState {
                session_id: 5,
                shape_id: 0x99,
                x: 30,
                y: 40,
                visible: true,
            })
        ));
        let t1 = t0 + MIN_CURSOR_STATE_INTERVAL;
        stream.commit_state_sent(5, 30, 40, true, t1);

        assert!(stream.queue_update(
            5,
            CursorUpdate {
                shape: None,
                x: 30,
                y: 40,
                visible: false,
            }
        ));
        let (msg, wait) = stream.take_pending_state(5, t1 + Duration::from_millis(1));
        assert!(wait.is_none());
        assert!(matches!(
            msg,
            Some(ControlMessage::CursorState {
                session_id: 5,
                shape_id: 0x99,
                x: 30,
                y: 40,
                visible: false,
            })
        ));
    }

    #[test]
    fn cursor_cache_resets_on_session_change_retire_and_backend_switch() {
        let state = RemoteWardHost::new(HostConfig::default()).state();
        state.session_id.store(10, Ordering::Release);
        state.set_capture_backend(Some(CaptureBackend::Dxgi));
        assert!(state.enable_cursor_capability(10));
        assert!(state.separate_cursor_flag.load(Ordering::Acquire));

        {
            let mut stream = state.cursor_stream.lock();
            stream.queue_update(
                10,
                CursorUpdate {
                    shape: Some(make_test_cursor_shape(0xabc, 16, 16, 1)),
                    x: 5,
                    y: 6,
                    visible: true,
                },
            );
            assert!(stream.take_pending_shape(10).is_some());
            stream.commit_shape_sent(10, 0xabc);
            stream.commit_state_sent(10, 5, 6, true, Instant::now());
        }

        state.set_capture_backend(Some(CaptureBackend::Wgc));
        assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
        assert!(!state.cursor_eligible(10));
        assert!(matches!(
            state.cursor_stream.lock().take_hide(10),
            Some(ControlMessage::CursorState {
                session_id: 10,
                shape_id: 0xabc,
                x: 5,
                y: 6,
                visible: false,
            })
        ));

        state.set_capture_backend(Some(CaptureBackend::Dxgi));
        assert!(state.separate_cursor_flag.load(Ordering::Acquire));
        {
            let mut stream = state.cursor_stream.lock();
            stream.queue_update(
                10,
                CursorUpdate {
                    shape: Some(make_test_cursor_shape(0xabc, 16, 16, 1)),
                    x: 5,
                    y: 6,
                    visible: true,
                },
            );
            assert!(stream.take_pending_shape(10).is_some());
            stream.commit_shape_sent(10, 0xabc);
        }

        assert!(retire_session(&state, 10, None, || {}));
        assert_eq!(state.cursor_cap_session.load(Ordering::Acquire), 0);
        assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
        assert!(state.cursor_stream.lock().take_pending_shape(10).is_none());
        assert!(state.cursor_stream.lock().take_hide(10).is_none());

        state.session_id.store(11, Ordering::Release);
        assert!(state.enable_cursor_capability(11));
        assert!(state.separate_cursor_flag.load(Ordering::Acquire));
        let _ = retire_for_shutdown(&state);
        assert_eq!(state.cursor_cap_session.load(Ordering::Acquire), 0);
        assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
    }
}
