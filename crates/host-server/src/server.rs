use parking_lot::{Mutex, RwLock};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

use crate::virtual_display::VirtualDisplayManager;
use core_protocol::{
    ControlMessage, FramePacketizer, InputPacket, ServerHello, StreamSize, VideoCodec,
    PROTOCOL_VERSION,
};
use core_transport::{CongestionConfig, CongestionController, PacedSender};
use host_capture::{CaptureBackend, ScreenCaptureSession};
use host_encode::{CaptureFrame, EncodeError, FrameInfo, Output, Pipeline, Settings};
use host_input::WindowsInputInjector;
type FrameCallback = host_capture::OnBackendFrameCallback;

pub struct HostConfig {
    pub bind_ip: std::net::IpAddr,
    pub stun: bool,
    pub lan_discovery: bool,
    pub clipboard: bool,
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

    /// Определяет активный токен аутентификации хоста:
    /// 1) `REMOTE_WARD_TOKEN` из переменных окружения (16-символьный hex, `0x`-hex или десятичный, != 0);
    /// 2) поле `auth_token` из `remote_ward_config.json`, если файл существует и значение != 0;
    /// 3) криптостойкая генерация ненулевого `u64` через `getrandom::getrandom`.
    pub fn config_path() -> std::path::PathBuf {
        std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Remote-Ward")
            .join("remote_ward_config.json")
    }
    pub fn resolve_auth_token() -> u64 {
        if let Ok(env_val) = std::env::var("REMOTE_WARD_TOKEN") {
            if let Some(token) = Self::parse_auth_token_str(&env_val) {
                return token;
            }
        }

        if let Ok(content) = std::fs::read_to_string(Self::config_path()) {
            if let Some(token) = parse_auth_token_from_json(&content) {
                return token;
            }
        }

        generate_nonzero_random_u64()
            .expect("Критическая ошибка CSPRNG: не удалось сгенерировать auth_token хоста")
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            bind_ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
            stun: false,
            lan_discovery: true,
            video_port: 48000,
            control_port: 48001,
            bitrate_kbps: 45_000, // 45 Мбит/с для кристальной четкости в динамике без "мыла"
            fps: 60,
            preferred_codec: VideoCodec::H264, // H.264 по умолчанию для гарантированной аппаратной совместимости
            monitor_index: 0,
            clipboard: std::env::var("REMOTE_WARD_CLIPBOARD").as_deref() == Ok("1"),
            auth_token: Self::resolve_auth_token(),
        }
    }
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
    pub client_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    pub client_control_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    pub public_endpoint: Arc<RwLock<Option<SocketAddr>>>,
    pub last_client_activity: Arc<parking_lot::Mutex<Instant>>,
    pub session_lifecycle_lock: Arc<Mutex<()>>,
    pub session_id: Arc<AtomicU64>,
    pub force_keyframe: Arc<AtomicBool>,
    pub selected_codec: Arc<RwLock<VideoCodec>>,
    pub is_running: Arc<AtomicBool>,
    pub capture_primed: AtomicBool,
    pub frame_counter: Arc<AtomicU64>,
    pub initial_bitrate_kbps: u32,
    pub target_bitrate_kbps: Arc<AtomicU32>,
    pub target_fps: Arc<AtomicU32>,
    pub stream_size: Arc<RwLock<StreamSize>>,
    pub display_width: Arc<AtomicU32>,
    pub display_height: Arc<AtomicU32>,
    pub target_monitor_index: Arc<AtomicU32>,
    pub local_cursor_enabled: Arc<AtomicBool>,
    pub host_audio_enabled: Arc<AtomicBool>,
    pub privacy_display_enabled: Arc<AtomicBool>,
    pub privacy_request: Arc<Mutex<Option<PrivacyDisplayRequest>>>,
    pub privacy_notify: Arc<tokio::sync::Notify>,
    pub keyframe_notify: Arc<tokio::sync::Notify>,
    pub virtual_mic: Arc<Mutex<Option<crate::mic_output::VirtualMicPlayer>>>,
    pub congestion: Arc<RwLock<CongestionController>>,
}

fn select_codec(
    hello: &core_protocol::ClientHello,
    mut open: impl FnMut(VideoCodec) -> bool,
) -> Option<VideoCodec> {
    let mut candidates = [VideoCodec::H264, VideoCodec::HEVC];
    if hello.preferred_codec == Some(VideoCodec::HEVC) {
        candidates.reverse();
    }
    candidates
        .into_iter()
        .find(|c| hello.supported_codecs.contains(c) && open(*c))
}

fn source_pixel(pixel: u32, coded: u32, source: u32) -> u32 {
    if coded < 2 || source < 2 {
        return 0;
    }
    let span = u64::from(coded - 1);
    ((u64::from(pixel.min(coded - 1)) * u64::from(source - 1) + span / 2) / span) as u32
}

fn prepare_session(
    state: &ServerState,
    video: &Mutex<Pipeline>,
    hello: &core_protocol::ClientHello,
    src: SocketAddr,
    expected_token: u64,
    fps: u32,
    (requested_rate, size): (Option<u32>, StreamSize),
) -> Result<(u64, VideoCodec, u32, u32), &'static str> {
    if hello.protocol_version != u32::from(PROTOCOL_VERSION) {
        return Err("incompatible protocol");
    }
    let bitrate_kbps = requested_rate.unwrap_or(state.initial_bitrate_kbps);
    if !(core_protocol::MIN_VIDEO_KBPS..=core_protocol::MAX_VIDEO_KBPS).contains(&bitrate_kbps) {
        return Err("invalid video rate");
    }
    if !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&fps) {
        return Err("invalid frame rate");
    }
    if hello.screen_width == 0
        || hello.screen_height == 0
        || !hello.dpi_scale.is_finite()
        || hello.dpi_scale <= 0.0
    {
        return Err("invalid display");
    }
    if expected_token == 0 || !constant_time_eq_u64(expected_token, hello.client_token) {
        return Err("invalid token");
    }
    let _guard = state.session_lifecycle_lock.lock();
    if !state.is_running.load(Ordering::Acquire) {
        return Err("host stopping");
    }
    let endpoint = *state.client_control_endpoint.read();
    let elapsed = state.last_client_activity.lock().elapsed();
    should_accept_client_hello(expected_token, hello.client_token, endpoint, src, elapsed)?;
    let mut slot = video.lock();
    let (w, h) = slot.dimensions().ok_or("waiting for capture device")?;
    if !core_protocol::valid_stream_size(w, h) {
        return Err("invalid capture dimensions");
    }
    let (w, h) = size.fit((w, h));
    let video_addr = if hello.video_port == 0 {
        src
    } else {
        SocketAddr::new(src.ip(), hello.video_port)
    };
    // A delayed reply may race a retransmitted hello. Reuse an identical live
    // session so the client can safely consume either response.
    let active = state.session_id.load(Ordering::Acquire);
    if active != 0
        && endpoint == Some(src)
        && *state.client_endpoint.read() == Some(video_addr)
        && state.target_fps.load(Ordering::Relaxed) == fps
        && slot.limit() == size
        && requested_rate.is_none_or(|rate| rate == state.congestion.read().bitrate_ceiling())
        && slot
            .codec()
            .is_some_and(|codec| hello.supported_codecs.contains(&codec))
        && elapsed < Duration::from_secs(2)
    {
        *state.last_client_activity.lock() = Instant::now();
        state.force_keyframe.store(true, Ordering::Release);
        state.keyframe_notify.notify_one();
        return Ok((active, slot.codec().ok_or("no common encoder")?, w, h));
    }
    let sid = generate_nonzero_random_u64().map_err(|_| "session ID unavailable")?;
    let previous = slot.limit();
    slot.set_limit(size);
    let codec = select_codec(hello, |codec| {
        match slot.prepare(Settings {
            codec,
            fps,
            bitrate_kbps,
        }) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(stage = "encoder_prepare", ?codec, width = w, height = h,
                    fps, bitrate_kbps, ?size, %error, "encoder unavailable");
                false
            }
        }
    })
    .ok_or_else(|| {
        slot.set_limit(previous);
        "no common encoder"
    })?;
    tracing::info!(
        stage = "encoder_prepare",
        ?codec,
        width = w,
        height = h,
        fps,
        bitrate_kbps,
        ?size,
        "encoder opened and produced a probe frame"
    );
    *state.stream_size.write() = size;
    *state.last_client_activity.lock() = Instant::now();
    *state.client_control_endpoint.write() = Some(src);
    *state.client_endpoint.write() = Some(video_addr);
    *state.selected_codec.write() = codec;
    start_congestion(state, bitrate_kbps);
    state.target_fps.store(fps, Ordering::Relaxed);
    state.host_audio_enabled.store(true, Ordering::Release);
    state.force_keyframe.store(true, Ordering::Release);
    state.session_id.store(sid, Ordering::Release);
    state.keyframe_notify.notify_one();
    Ok((sid, codec, w, h))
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
            client_endpoint: Arc::new(RwLock::new(None)),
            client_control_endpoint: Arc::new(RwLock::new(None)),
            public_endpoint: Arc::new(RwLock::new(None)),
            last_client_activity: Arc::new(Mutex::new(Instant::now())),
            session_lifecycle_lock: Arc::new(Mutex::new(())),
            session_id: Arc::new(AtomicU64::new(0)),
            force_keyframe: Arc::new(AtomicBool::new(true)),
            selected_codec: Arc::new(RwLock::new(config.preferred_codec)),
            is_running: Arc::new(AtomicBool::new(true)),
            capture_primed: AtomicBool::new(false),
            frame_counter: Arc::new(AtomicU64::new(0)),
            initial_bitrate_kbps: initial_bitrate,
            target_bitrate_kbps: Arc::new(AtomicU32::new(initial_bitrate)),
            target_fps: Arc::new(AtomicU32::new(config.fps)),
            stream_size: Default::default(),
            display_width: Arc::new(AtomicU32::new(0)),
            display_height: Arc::new(AtomicU32::new(0)),
            target_monitor_index: Arc::new(AtomicU32::new(config.monitor_index)),
            local_cursor_enabled: Arc::new(AtomicBool::new(false)),
            host_audio_enabled: Arc::new(AtomicBool::new(true)),
            privacy_display_enabled: Arc::new(AtomicBool::new(false)),
            privacy_request: Arc::new(Mutex::new(None)),
            privacy_notify: Arc::new(tokio::sync::Notify::new()),
            keyframe_notify: Arc::new(tokio::sync::Notify::new()),
            virtual_mic: Arc::new(Mutex::new(None)),
            congestion,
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

        // 1. Создаем сокет для управления и ввода с оптимизацией буферов и QoS DSCP
        let control_socket =
            Arc::new(UdpSocket::bind((self.config.bind_ip, self.config.control_port)).await?);
        let video_socket_raw =
            std::net::UdpSocket::bind((self.config.bind_ip, self.config.video_port))?;
        let _console = crate::virtual_display::ConsoleGuard::install()
            .map_err(|e| tracing::debug!(%e,"console handler unavailable"))
            .ok();
        tokio::task::spawn_blocking(crate::virtual_display::recover_orphan).await??;
        core_transport::optimize_udp_socket(&control_socket);
        tracing::info!(
            "Управляющий сокет (Control & Input) слушает на порту {} с QoS DSCP 46",
            self.config.control_port
        );

        // Определение публичного адреса хоста через STUN без конкуренции на recv_from(control_socket):
        // задача только отправляет STUN Binding Request, а ответ читает единый цикл control_task
        let (stun_request, stun_tx_id) = core_transport::build_binding_request();
        let use_stun = self.config.stun;
        let stun_task = {
            let stun_socket = Arc::clone(&control_socket);
            let public_endpoint_state = Arc::clone(&self.state.public_endpoint);
            let is_running_stun = Arc::clone(&self.state.is_running);
            tokio::spawn(async move {
                if !use_stun {
                    return;
                }
                for &server in core_transport::DEFAULT_STUN_SERVERS {
                    if !is_running_stun.load(Ordering::Relaxed)
                        || public_endpoint_state.read().is_some()
                    {
                        return;
                    }
                    if let Ok(mut addrs) = tokio::net::lookup_host(server).await {
                        if let Some(server_addr) = addrs.find(|a| a.is_ipv4()) {
                            let _ = stun_socket.send_to(&stun_request, server_addr).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    if public_endpoint_state.read().is_some() {
                        return;
                    }
                }
                if public_endpoint_state.read().is_none() {
                    tracing::info!(
                        "[WAN NAT] Публичный STUN-адрес не определен (активен режим локальной сети LAN)"
                    );
                }
            })
        };

        // Фоновая рассылка UDP-маяков (LAN Discovery) для мгновенного обнаружения лаунчером клиента
        let lan_discovery = self.config.lan_discovery;
        let bind_ip = self.config.bind_ip;
        let discovery_task = {
            let is_running_discovery = Arc::clone(&self.state.is_running);
            let control_port = self.config.control_port;
            let video_port = self.config.video_port;
            let fps = self.config.fps;
            let display_w_atomic = Arc::clone(&self.state.display_width);
            let display_h_atomic = Arc::clone(&self.state.display_height);
            let gpu_name_beacon = gpu_name.clone();

            tokio::spawn(async move {
                if !lan_discovery {
                    return;
                }
                let broadcast_sock = match tokio::net::UdpSocket::bind((bind_ip, 0)).await {
                    Ok(s) => {
                        let _ = s.set_broadcast(true);
                        s
                    }
                    Err(e) => {
                        tracing::warn!("Не удалось открыть сокет LAN Discovery: {:?}", e);
                        return;
                    }
                };

                let computer_name =
                    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RemoteWard-Host".to_string());
                let local_ip = if bind_ip.is_unspecified() {
                    core_transport::get_local_ip()
                } else {
                    Some(bind_ip)
                }
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
                let broadcast_targets = get_broadcast_targets(&local_ip);

                // Отдельный сокет, привязанный к физическому LAN IP, чтобы broadcast-пакеты
                // не перехватывались маршрутами VPN-адаптеров (например, 255.255.255.255/32 через TUN)
                let lan_bcast_sock = local_ip
                    .parse::<std::net::Ipv4Addr>()
                    .ok()
                    .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
                    .and_then(|v4| {
                        let bind_addr = SocketAddr::new(std::net::IpAddr::V4(v4), 0);
                        std::net::UdpSocket::bind(bind_addr).ok().and_then(|s| {
                            let _ = s.set_broadcast(true);
                            let _ = s.set_nonblocking(true);
                            tokio::net::UdpSocket::from_std(s).ok()
                        })
                    });

                tracing::info!(
                    "LAN Discovery маяк активен: имя '{}', IP {}, порт {}",
                    computer_name,
                    local_ip,
                    core_protocol::DISCOVERY_PORT
                );

                while is_running_discovery.load(Ordering::Relaxed) {
                    let w = display_w_atomic.load(Ordering::Relaxed);
                    let h = display_h_atomic.load(Ordering::Relaxed);

                    let beacon = core_protocol::HostBeacon {
                        server_name: computer_name.clone(),
                        host_ip: local_ip.clone(),
                        control_port,
                        video_port,
                        display_width: if w > 0 { w } else { 2560 },
                        display_height: if h > 0 { h } else { 1440 },
                        max_fps: fps,
                        gpu_name: gpu_name_beacon.clone(),
                    };

                    if let Ok(bytes) = beacon.to_bytes() {
                        for target in &broadcast_targets {
                            let _ = broadcast_sock.send_to(&bytes, target).await;
                        }
                        if let Some(ref lan_sock) = lan_bcast_sock {
                            for target in &broadcast_targets {
                                if !target.ip().is_loopback() {
                                    let _ = lan_sock.send_to(&bytes, target).await;
                                }
                            }
                        }
                    }

                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
            })
        };

        // 2. Создаем сокет для видеопотока с отключенным SIO_UDP_CONNRESET, буферами 4 МБ и QoS DSCP 34 (AF41)
        let _ = video_socket_raw.set_read_timeout(Some(Duration::from_millis(200)));
        core_transport::optimize_std_udp_socket(&video_socket_raw);
        let control_socket = Arc::new(core_transport::secure::Control::server(control_socket));
        let video_socket = control_socket.media(video_socket_raw);
        tracing::info!(
            "Видеосокет (UDP Stream) открыт на порту {} с SIO_UDP_CONNRESET=off, буфером 4 МБ и QoS DSCP 34 (AF41)",
            self.config.video_port
        );

        // Фоновый поток сопряжения видеоканала (Hole Punch / NAT traversal)
        let hole_punch_thread = {
            let video_socket_punch = Arc::clone(&video_socket);
            let state_punch = Arc::clone(&self.state);
            std::thread::Builder::new()
                .name("hole-punch".into())
                .spawn(move || {
                    let mut audio_rx=crate::audio::AudioRx::default();
                    let mut punch_buf = [0u8; 2048];
                    while state_punch.is_running.load(Ordering::Relaxed) {
                        if let Ok((len, src)) = video_socket_punch.recv_from(&mut punch_buf) {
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
                                            let mut endpoint = state_punch.client_endpoint.write();
                                            // Повторная проверка под write-локом защищает от гонки с Disconnect/Watchdog
                                            if state_punch.session_id.load(Ordering::SeqCst)
                                                == expected_sid
                                                && endpoint.as_ref() != Some(&src)
                                            {
                                                tracing::info!(
                                                    "Видеосокет хоста успешно сопряжен с клиентом: {} (получен HOLE_PUNCH session: {})!",
                                                    src,
                                                    hdr.get_session_id()
                                                );
                                                *endpoint = Some(src);
                                                state_punch
                                                    .force_keyframe
                                                    .store(true, Ordering::SeqCst);
                                            }
                                        }
                                    } else if matches!(
                                        hdr.get_channel(),
                                        Ok(core_protocol::ChannelId::AudioClientToHost)
                                    ) {
                                        let expected_sid =
                                            state_punch.session_id.load(Ordering::Acquire);
                                        if expected_sid != 0
                                            && hdr.get_session_id() == expected_sid
                                        {
                                            let media_ep = *state_punch.client_endpoint.read();
                                            let ctrl_ep =
                                                *state_punch.client_control_endpoint.read();
                                            if is_exact_endpoint(media_ep, src)
                                                || should_accept_hole_punch(
                                                    expected_sid,
                                                    hdr.get_session_id(),
                                                    ctrl_ep,
                                                    src,
                                                )
                                            {
                                                if let Some(mic)=state_punch.virtual_mic.lock().as_ref(){
                                                    audio_rx.receive(hdr,payload,|pcm|mic.queue_pcm(pcm));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                })?
        };

        let paced_sender = Arc::new(PacedSender::new(Arc::clone(&video_socket), self.config.fps));

        // Выделенный поток с ограниченной очередью для ретрансмита NACK, чтобы блокирующие
        // UDP send_to не останавливали воркеры асинхронного рантайма Tokio
        struct NackRequest {
            frame_id: u32,
            missing_indices: Vec<u16>,
            target_addr: SocketAddr,
        }

        let (nack_tx, mut nack_rx) = tokio::sync::mpsc::channel::<NackRequest>(64);
        let nack_thread = {
            let is_running_nack = Arc::clone(&self.state.is_running);
            let paced_sender_nack = Arc::clone(&paced_sender);
            std::thread::Builder::new()
                .name("nack-retransmit".into())
                .spawn(move || {
                    while is_running_nack.load(Ordering::Relaxed) {
                        match nack_rx.blocking_recv() {
                            Some(req) => {
                                let count = paced_sender_nack.handle_nack_retransmit(
                                    req.frame_id,
                                    &req.missing_indices,
                                    req.target_addr,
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

        let video = Arc::new(Mutex::new(Pipeline::default()));
        let control_video = Arc::clone(&video);

        // Фоновая задача обработки управляющих сообщений и ввода
        let control_task = {
            let socket = Arc::clone(&control_socket);
            let state = Arc::clone(&self.state);
            let injector = Arc::clone(&self.input_injector);
            let paced_sender_ctrl = Arc::clone(&paced_sender);
            let nack_tx_ctrl = nack_tx;
            let config_fps = self.config.fps;
            let share = self.config.clipboard;
            let mut clip = None;
            let mut clip_sid = 0;
            const ABR_KEYFRAME_COOLDOWN: Duration = Duration::from_millis(500);
            let mut last_abr_keyframe = Instant::now() - ABR_KEYFRAME_COOLDOWN;
            let expected_token = self.config.auth_token;
            tokio::spawn(async move {
                let mut buf = [0u8; 4120];
                let mut plain = [0; 4096];
                let mut input_sequence = None;
                while state.is_running.load(Ordering::Relaxed) {
                    let recv_res = tokio::select! {
                        res = socket.raw.recv_from(&mut buf) => res,
                        _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                    };
                    match recv_res {
                        Ok((len, src)) => {
                            if !state.is_running.load(Ordering::Acquire) {
                                break;
                            }
                            let data = &buf[..len];
                            if data.is_empty() {
                                continue;
                            }

                            // 0. Если STUN-ответ ещё не получен, проверяем STUN Binding Response
                            if use_stun && state.public_endpoint.read().is_none() {
                                if let Ok(public_addr) =
                                    core_transport::parse_binding_response(data, &stun_tx_id)
                                {
                                    *state.public_endpoint.write() = Some(public_addr);
                                    tracing::info!(
                                        "============================================================"
                                    );
                                    tracing::info!(
                                        "   ПУБЛИЧНЫЙ АДРЕС ХОСТА ДЛЯ ПОДКЛЮЧЕНИЯ ИЗ ИНТЕРНЕТА (WAN):  "
                                    );
                                    tracing::info!(
                                        "   -> {}                                          ",
                                        public_addr
                                    );
                                    tracing::info!(
                                        "============================================================"
                                    );
                                    continue;
                                }
                            }

                            let Some(n) =
                                socket.incoming(src, expected_token, data, &mut plain).await
                            else {
                                continue;
                            };
                            let data = &plain[..n];
                            // 1. Проверяем пакеты ввода (MSG_TYPE_INPUT)
                            // Пакеты ввода поступают по управляющему сокету клиента: проверяем точный SocketAddr,
                            // активный session_id != 0 и совпадение session_id пакета ДО обновления last_client_activity.
                            if data[0] == core_protocol::MSG_TYPE_INPUT {
                                let is_authorized_endpoint = {
                                    let ctrl = state.client_control_endpoint.read();
                                    is_exact_endpoint(*ctrl, src)
                                };

                                if is_authorized_endpoint {
                                    let active_sid = state.session_id.load(Ordering::SeqCst);
                                    if active_sid != 0 {
                                        if let Ok(mut input_pkt) = InputPacket::from_packet(data) {
                                            if input_pkt.session_id == active_sid {
                                                if input_sequence.is_some_and(|(sid, seq)| {
                                                    sid == active_sid
                                                        && !core_transport::is_newer_frame(
                                                            input_pkt.sequence,
                                                            seq,
                                                        )
                                                }) {
                                                    continue;
                                                }
                                                input_sequence =
                                                    Some((active_sid, input_pkt.sequence));
                                                *state.last_client_activity.lock() = Instant::now();
                                                if let core_protocol::InputEvent::MouseMoveAbsolute { x, y } = &mut input_pkt.event {
                                                    let size = *state.stream_size.read();
                                                    if size != StreamSize::Native {
                                                        let (_,_,w,h) = injector.region_snapshot();
                                                        let (cw,ch) = size.fit((w,h));
                                                        *x = source_pixel(*x,cw,w);
                                                        *y = source_pixel(*y,ch,h);
                                                    }
                                                }
                                                if let Err(e) = injector.inject(&input_pkt.event) {
                                                    tracing::trace!(
                                                        "Ошибка инжекции ввода: {:?}",
                                                        e
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            // 2. Проверяем управляющие сообщения (MSG_TYPE_CONTROL)
                            if let Ok(ctrl_msg) = ControlMessage::from_packet(data) {
                                let active_sid = state.session_id.load(Ordering::SeqCst);
                                let is_known_client = {
                                    let ctrl = state.client_control_endpoint.read();
                                    is_exact_endpoint(*ctrl, src)
                                };
                                let is_authorized_session = is_known_client
                                    && active_sid != 0
                                    && ctrl_msg.session_id() == Some(active_sid);

                                // Обновляем last_client_activity СТРОГО после парсинга и проверки session_id == active_sid
                                if is_authorized_session {
                                    *state.last_client_activity.lock() = Instant::now();
                                }

                                let initial_limits = match &ctrl_msg {
                                    ControlMessage::ClientHelloWithSize {
                                        video_kbps,
                                        size,
                                        ..
                                    } => (Some(*video_kbps), *size),
                                    ControlMessage::ClientHelloWithRate { video_kbps, .. } => {
                                        (Some(*video_kbps), StreamSize::Native)
                                    }
                                    _ => (None, StreamSize::Native),
                                };
                                match ctrl_msg {
                                    ControlMessage::ClientHello(hello)
                                    | ControlMessage::ClientHelloWithSize { hello, .. }
                                    | ControlMessage::ClientHelloWithRate { hello, .. } => {
                                        if expected_token == 0
                                            || !constant_time_eq_u64(
                                                hello.client_token,
                                                expected_token,
                                            )
                                        {
                                            continue;
                                        }
                                        let session_state = Arc::clone(&state);
                                        let slot = Arc::clone(&control_video);
                                        let request = hello.clone();
                                        let negotiated_fps =
                                            negotiate_client_fps(hello.target_fps, config_fps);
                                        let prepared = tokio::task::spawn_blocking(move || {
                                            prepare_session(
                                                &session_state,
                                                &slot,
                                                &request,
                                                src,
                                                expected_token,
                                                negotiated_fps,
                                                initial_limits,
                                            )
                                        })
                                        .await;
                                        let (new_sid, selected, real_w, real_h) = match prepared {
                                            Ok(Ok(plan)) => plan,
                                            Ok(Err(reason)) => {
                                                tracing::warn!(stage = "host_handshake", reason,
                                                    offered = ?hello.supported_codecs, preferred = ?hello.preferred_codec,
                                                    width = hello.screen_width, height = hello.screen_height,
                                                    fps = negotiated_fps, "ClientHello rejected");
                                                if reason == "no common encoder" {
                                                    let rejection = ControlMessage::Disconnect {
                                                        session_id: 0,
                                                        reason: "no_common_codec".into(),
                                                    };
                                                    if let Ok(bytes) = rejection.to_packet() {
                                                        let _ = socket.send_to(&bytes, src).await;
                                                    }
                                                }
                                                continue;
                                            }
                                            Err(err) => {
                                                tracing::error!(%err, "encoder setup failed");
                                                continue;
                                            }
                                        };

                                        socket.activate(src);
                                        tracing::info!(
                                            "Клиент подключился: {} (v{}) с адреса {} [session_id={}]",
                                            hello.client_name,
                                            hello.client_version,
                                            src,
                                            new_sid
                                        );

                                        // Синхронизируем инжектор ввода с координатами и разрешением активного монитора хоста
                                        if real_w > 0 && real_h > 0 {
                                            let mon_idx =
                                                state.target_monitor_index.load(Ordering::Relaxed);
                                            sync_injector_region_blocking(
                                                &injector,
                                                mon_idx,
                                                state.display_width.load(Ordering::Relaxed),
                                                state.display_height.load(Ordering::Relaxed),
                                            )
                                            .await;
                                        }

                                        // Авто-согласование стратегии трансляции (UltraLAN, StandardWiFi, WanRemote)
                                        let is_local_lan = src.ip().is_loopback()
                                            || match src.ip() {
                                                std::net::IpAddr::V4(ipv4) => ipv4.is_private(),
                                                std::net::IpAddr::V6(_) => false,
                                            };

                                        let client_refresh_rate = hello.display_refresh_rate;

                                        let strategy = if is_local_lan {
                                            if negotiated_fps >= 90 || client_refresh_rate >= 90 {
                                                core_protocol::StreamingStrategy::UltraLan
                                            } else {
                                                core_protocol::StreamingStrategy::StandardWifi
                                            }
                                        } else {
                                            core_protocol::StreamingStrategy::WanRemote
                                        };

                                        tracing::info!(
                                            "[АВТО-СТРАТЕГИЯ] Согласована стратегия: {:?} [FPS: {}, FastSync: {}, Кодек: {:?}]",
                                            strategy, negotiated_fps, hello.supports_tearing, selected
                                        );

                                        state.target_fps.store(negotiated_fps, Ordering::Relaxed);
                                        paced_sender_ctrl.set_target_fps(negotiated_fps);

                                        let response = ControlMessage::ServerHello(ServerHello {
                                            server_name: "remote-ward-host".into(),
                                            server_version: "0.1.0".into(),
                                            protocol_version: PROTOCOL_VERSION as u32,
                                            session_id: new_sid,
                                            selected_codec: selected,
                                            strategy,
                                            width: real_w,
                                            height: real_h,
                                            target_fps: negotiated_fps,
                                            nack_enabled: hello.supports_nack,
                                        });

                                        if let Ok(resp_bytes) = response.to_packet() {
                                            let _ = socket.send_to(&resp_bytes, src).await;
                                            tracing::info!(
                                                "Сессия установлена. Кодек: {:?}, адрес клиента: {}",
                                                selected, src
                                            );
                                        }
                                    }

                                    ControlMessage::RequestKeyframe { reason, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::debug!(
                                            "Клиент запросил ключевой кадр: {}",
                                            reason
                                        );
                                        state.force_keyframe.store(true, Ordering::SeqCst);
                                        state.keyframe_notify.notify_one();
                                    }

                                    ControlMessage::Nack {
                                        frame_id,
                                        missing_packet_indices,
                                        ..
                                    } if is_authorized_session => {
                                        if let Some(target) = *state.client_endpoint.read() {
                                            let mut sanitized = missing_packet_indices;
                                            sanitized.sort_unstable();
                                            sanitized.dedup();
                                            if sanitized.len() > 32 {
                                                sanitized.truncate(32);
                                            }
                                            if !sanitized.is_empty() {
                                                if let Err(
                                                    tokio::sync::mpsc::error::TrySendError::Full(_),
                                                ) = nack_tx_ctrl.try_send(NackRequest {
                                                    frame_id,
                                                    missing_indices: sanitized,
                                                    target_addr: target,
                                                }) {
                                                    tracing::trace!(
                                                        "[NACK] Очередь ретрансмитов заполнена, пропуск NACK для кадра #{}",
                                                        frame_id
                                                    );
                                                }
                                            }
                                        }
                                    }

                                    ControlMessage::Clipboard {
                                        serial, ack, text, ..
                                    } if share && is_authorized_session => {
                                        if clip_sid != active_sid {
                                            clip_sid = active_sid;
                                            clip =
                                                Some(crate::clipboard::SharedExchange::default());
                                        }
                                        if let Some(exchange) = clip.as_mut() {
                                            exchange.receive(serial, ack, text).await;
                                            if let Ok(bytes) =
                                                exchange.packet(active_sid).await.to_packet()
                                            {
                                                let _ = socket.send_to(&bytes, src).await;
                                            }
                                        }
                                    }
                                    ControlMessage::Ping {
                                        session_id: ping_sid,
                                        sequence,
                                        send_timestamp_us,
                                    } => {
                                        if let Some(pong) = active_pong(
                                            &state,
                                            src,
                                            ping_sid,
                                            sequence,
                                            send_timestamp_us,
                                        ) {
                                            if let Ok(pong_bytes) = pong.to_packet() {
                                                let _ = socket.send_to(&pong_bytes, src).await;
                                            }
                                        }
                                    }

                                    ControlMessage::ChangeStreamSettings {
                                        target_bitrate_kbps,
                                        target_fps,
                                        ..
                                    } if is_authorized_session => {
                                        let clamped = target_bitrate_kbps.clamp(
                                            core_protocol::MIN_VIDEO_KBPS,
                                            core_protocol::MAX_VIDEO_KBPS,
                                        );
                                        let clamped_fps = clamp_target_fps(target_fps);
                                        let old = state
                                            .target_bitrate_kbps
                                            .swap(clamped, Ordering::SeqCst);
                                        let old_fps =
                                            state.target_fps.swap(clamped_fps, Ordering::SeqCst);
                                        paced_sender_ctrl.set_target_fps(clamped_fps);
                                        {
                                            let mut cc = state.congestion.write();
                                            cc.set_bitrate_ceiling(clamped);
                                            cc.set_target_bitrate(clamped);
                                        }
                                        tracing::info!(
                                            "[СЕТЬ] Клиент запросил изменение параметров: битрейт {} -> {} кбит/с, FPS {} -> {}",
                                            old, clamped, old_fps, clamped_fps
                                        );
                                    }

                                    ControlMessage::ClientStats {
                                        rtt_us,
                                        packet_loss_rate,
                                        nack_sent_count,
                                        ..
                                    } if is_authorized_session => {
                                        if !packet_loss_rate.is_finite() {
                                            continue;
                                        }
                                        // Полноценная динамическая ABR-адаптация через CongestionController (EWMA RTT + AIMD + NACK)
                                        let (new_bitrate, want_keyframe) = {
                                            let mut cc = state.congestion.write();
                                            let rate = cc.update_feedback_with_repairs(
                                                rtt_us,
                                                packet_loss_rate,
                                                nack_sent_count,
                                            );
                                            (rate, cc.take_keyframe_request())
                                        };
                                        state
                                            .target_bitrate_kbps
                                            .store(new_bitrate, Ordering::SeqCst);

                                        if want_keyframe
                                            && last_abr_keyframe.elapsed() >= ABR_KEYFRAME_COOLDOWN
                                        {
                                            state.force_keyframe.store(true, Ordering::SeqCst);
                                            state.keyframe_notify.notify_one();
                                            last_abr_keyframe = Instant::now();
                                        }
                                    }

                                    ControlMessage::SwitchMonitor { monitor_index, .. }
                                        if is_authorized_session =>
                                    {
                                        if state.privacy_display_enabled.load(Ordering::Acquire) {
                                            tracing::debug!(
                                                "Пропуск SwitchMonitor: активен приватный виртуальный дисплей"
                                            );
                                            continue;
                                        }
                                        let monitors = tokio::task::spawn_blocking(
                                            ScreenCaptureSession::enumerate_monitors,
                                        )
                                        .await
                                        .ok()
                                        .and_then(|res| res.ok())
                                        .unwrap_or_default();
                                        let count = if monitors.is_empty() {
                                            1
                                        } else {
                                            monitors.len() as u32
                                        };
                                        let actual_index = monitor_index % count;
                                        tracing::info!(
                                            "Клиент запросил переключение монитора: индекс {} (всего мониторов: {}) -> выбор: #{}",
                                            monitor_index, count, actual_index
                                        );
                                        state
                                            .target_monitor_index
                                            .store(actual_index, Ordering::SeqCst);
                                        state.force_keyframe.store(true, Ordering::SeqCst);
                                        state.keyframe_notify.notify_one();
                                    }

                                    ControlMessage::SetPrivacyDisplay {
                                        enabled,
                                        width,
                                        height,
                                        refresh_rate,
                                        ..
                                    } if is_authorized_session => {
                                        tracing::info!(
                                            "Клиент запросил приватный виртуальный дисплей: enabled={}, {}x{}@{}Hz",
                                            enabled, width, height, refresh_rate
                                        );
                                        *state.privacy_request.lock() =
                                            Some(PrivacyDisplayRequest {
                                                session_id: active_sid,
                                                enabled,
                                                width,
                                                height,
                                                refresh_rate,
                                            });
                                        state.privacy_notify.notify_one();
                                    }

                                    ControlMessage::SetLocalCursor { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::info!("Клиент установил локальный аппаратный курсор (0 мс задержки): {}", enabled);
                                        state.local_cursor_enabled.store(enabled, Ordering::SeqCst);
                                    }

                                    ControlMessage::SetHostAudioEnabled { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::info!(
                                            "Клиент установил отправку системного звука хоста: {}",
                                            enabled
                                        );
                                        state.host_audio_enabled.store(enabled, Ordering::SeqCst);
                                    }

                                    ControlMessage::SetMicEnabled { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        let (ack_enabled, ack_err) = if enabled {
                                            let already_active = state.virtual_mic.lock().is_some();
                                            if already_active {
                                                (true, None)
                                            } else {
                                                match tokio::task::spawn_blocking(
                                                    crate::mic_output::VirtualMicPlayer::start,
                                                )
                                                .await
                                                {
                                                    Ok(Ok(player)) => {
                                                        tracing::info!(
                                                            "Виртуальный микрофон хоста активирован ({})",
                                                            player.device_name()
                                                        );
                                                        *state.virtual_mic.lock() = Some(player);
                                                        (true, None)
                                                    }
                                                    Ok(Err(err)) => {
                                                        tracing::warn!(
                                                            "Не удалось включить виртуальный микрофон хоста: {}",
                                                            err
                                                        );
                                                        (false, Some(err))
                                                    }
                                                    Err(e) => (
                                                        false,
                                                        Some(format!("spawn_blocking failed: {e}")),
                                                    ),
                                                }
                                            }
                                        } else {
                                            let prev = state.virtual_mic.lock().take();
                                            if prev.is_some() {
                                                let _ = tokio::task::spawn_blocking(move || {
                                                    drop(prev);
                                                })
                                                .await;
                                                tracing::info!(
                                                    "Виртуальный микрофон хоста отключён"
                                                );
                                            }
                                            (false, None)
                                        };

                                        let ack = ControlMessage::MicStatusAck {
                                            session_id: active_sid,
                                            enabled: ack_enabled,
                                            error: ack_err,
                                        };
                                        if let Ok(pkt) = ack.to_packet() {
                                            let _ = socket.send_to(&pkt, src).await;
                                        }
                                    }

                                    ControlMessage::Disconnect { reason, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::info!("Клиент отключился: {}", reason);
                                        let disconnected = {
                                            let _session_guard =
                                                state.session_lifecycle_lock.lock();
                                            if state
                                                .session_id
                                                .compare_exchange(
                                                    active_sid,
                                                    0,
                                                    Ordering::SeqCst,
                                                    Ordering::Acquire,
                                                )
                                                .is_ok()
                                            {
                                                *state.client_endpoint.write() = None;
                                                *state.client_control_endpoint.write() = None;
                                                true
                                            } else {
                                                false
                                            }
                                        };
                                        if disconnected {
                                            reset_session_congestion(&state);
                                            injector.release_all();
                                            *state.virtual_mic.lock() = None;
                                            state.privacy_notify.notify_one();
                                        }
                                    }

                                    _ => {}
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("Ошибка чтения control сокета: {:?}", e);
                        }
                    }
                }
            })
        };

        // Фоновый Watchdog активности клиента (Stuck Keys @ 2s, Session Expire @ HOST_SESSION_EXPIRE_MS)
        let watchdog_task = {
            let state_wd = Arc::clone(&self.state);
            let injector_wd = Arc::clone(&self.input_injector);
            let socket_wd = Arc::clone(&control_socket);
            tokio::spawn(async move {
                const STUCK_KEYS_TIMEOUT: Duration = Duration::from_millis(2000);
                const SESSION_EXPIRE_TIMEOUT: Duration =
                    Duration::from_millis(core_protocol::HOST_SESSION_EXPIRE_MS);
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                let mut keys_released_for_idle = false;
                while state_wd.is_running.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let ctrl_addr = *state_wd.client_control_endpoint.read();
                    let has_client =
                        ctrl_addr.is_some() || state_wd.client_endpoint.read().is_some();
                    if has_client {
                        let idle = state_wd.last_client_activity.lock().elapsed();
                        if idle > STUCK_KEYS_TIMEOUT {
                            if !keys_released_for_idle {
                                injector_wd.release_all();
                                keys_released_for_idle = true;
                            }
                        } else {
                            keys_released_for_idle = false;
                        }
                        if idle > SESSION_EXPIRE_TIMEOUT {
                            let timed_out_sid = state_wd.session_id.load(Ordering::Acquire);
                            if try_expire_session_atomic(
                                &state_wd,
                                timed_out_sid,
                                SESSION_EXPIRE_TIMEOUT,
                            ) {
                                tracing::warn!(
                                    "Таймаут сессии клиента (>{} мс без активности, sid={}). Сброс состояния клавиш и сессии.",
                                    SESSION_EXPIRE_TIMEOUT.as_millis(),
                                    timed_out_sid
                                );
                                injector_wd.release_all();
                                if let Some(addr) = ctrl_addr {
                                    let disc = ControlMessage::Disconnect {
                                        session_id: timed_out_sid,
                                        reason: "session_timeout".into(),
                                    };
                                    if let Ok(pkt) = disc.to_packet() {
                                        let _ = socket_wd.send_to(&pkt, addr).await;
                                    }
                                }
                                state_wd.privacy_notify.notify_one();
                                keys_released_for_idle = false;
                            }
                        }
                    } else {
                        keys_released_for_idle = false;
                    }
                }
            })
        };

        // 3. Запуск конвейера захвата и кодирования кадров

        // Структура исходящего кадра для развязки захвата экрана и сетевой отправки с пейсингом
        struct OutgoingVideoFrame {
            generation: host_encode::Generation,
            session_id: u64,
            frame_id: u32,
            packet_count: usize,
            packets: Vec<Vec<u8>>,
            target_addr: SocketAddr,
        }

        // Выделенный асинхронный поток отправки видеопакетов (WGC больше не блокируется пейсингом!)
        const PACKET_POOL_CAPACITY: usize = 8;
        const PREALLOCATED_PACKETS_PER_FRAME: usize = 64;
        let (sender_tx, mut sender_rx) = tokio::sync::mpsc::channel::<OutgoingVideoFrame>(4);
        let (packet_pool_tx, packet_pool_rx) =
            std::sync::mpsc::sync_channel::<Vec<Vec<u8>>>(PACKET_POOL_CAPACITY);
        for _ in 0..PACKET_POOL_CAPACITY {
            let mut preallocated = Vec::with_capacity(PREALLOCATED_PACKETS_PER_FRAME);
            for _ in 0..PREALLOCATED_PACKETS_PER_FRAME {
                preallocated.push(Vec::with_capacity(
                    core_protocol::DatagramHeader::SIZE + core_protocol::DEFAULT_MAX_PAYLOAD_SIZE,
                ));
            }
            let _ = packet_pool_tx.try_send(preallocated);
        }
        let is_running_sender = Arc::clone(&self.state.is_running);
        let paced_sender_worker = Arc::clone(&paced_sender);

        let packet_pool_tx_capture = packet_pool_tx.clone();
        let sender_state = Arc::clone(&self.state);
        let video_sender_thread = std::thread::Builder::new()
            .name("video-sender".into())
            .spawn(move || {
                while is_running_sender.load(Ordering::Relaxed) {
                    match sender_rx.blocking_recv() {
                        Some(frame) => {
                            if !frame.generation.is_active()
                                || frame.session_id
                                    != sender_state.session_id.load(Ordering::Acquire)
                            {
                                let _ = packet_pool_tx.try_send(frame.packets);
                                continue;
                            }
                            if let Err(e) = paced_sender_worker.send_frame_packets(
                                frame.frame_id,
                                &frame.packets[..frame.packet_count],
                                frame.target_addr,
                            ) {
                                tracing::warn!("Ошибка отправки видеопакетов: {:?}", e);
                            }
                            let _ = packet_pool_tx.try_send(frame.packets);
                        }
                        None => break,
                    }
                }
            })?;

        let capture_paused = Arc::new(AtomicBool::new(false));
        let encoder_clone = Arc::clone(&video);
        let capture_paused_clone = Arc::clone(&capture_paused);
        let last_capture_frame_at = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));
        let last_capture_frame_at_cb = Arc::clone(&last_capture_frame_at);
        let last_idle_retain_at = Mutex::new(Instant::now() - Duration::from_secs(1));
        let send_capacity = sender_tx.clone();
        let stream_start_instant = Instant::now();

        // 4. Запуск фонового захвата системного звука Windows (WASAPI Loopback)
        let state_audio = Arc::clone(&self.state);
        let state_audio_active = Arc::clone(&self.state);
        let video_socket_audio = Arc::clone(&video_socket);
        let mut audio_tx = crate::audio::AudioTx::default();

        let audio_capture = match crate::audio_capture::WasapiAudioCapture::start_with_active_check(
            move || {
                state_audio_active.session_id.load(Ordering::Relaxed) != 0
                    && state_audio_active.client_endpoint.read().is_some()
                    && state_audio_active
                        .host_audio_enabled
                        .load(Ordering::Relaxed)
            },
            move |pcm_data, timestamp_us| {
                if !state_audio.host_audio_enabled.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(target_addr) = *state_audio.client_endpoint.read() {
                    let active_sid = state_audio.session_id.load(Ordering::Relaxed);
                    audio_tx.send(
                        active_sid,
                        core_protocol::ChannelId::AudioHostToClient,
                        timestamp_us,
                        pcm_data,
                        |datagram| {
                            let _ = video_socket_audio.send_to(datagram, target_addr);
                        },
                    );
                }
            },
        ) {
            Ok(cap) => Some(cap),
            Err(e) => {
                tracing::warn!("WASAPI Loopback аудиозахват недоступен: {:?}", e);
                None
            }
        };

        let output_state = Arc::clone(&self.state);
        let output_tx = sender_tx.downgrade();
        let packet_pool = Mutex::new(packet_pool_rx);
        let output: Output = Arc::new(move |unit| {
            if !output_state.is_running.load(Ordering::Acquire)
                || output_state.session_id.load(Ordering::Acquire) != unit.session_id
            {
                return false;
            }
            let Some(target_addr) = *output_state.client_endpoint.read() else {
                return false;
            };
            let Some(tx) = output_tx.upgrade() else {
                return false;
            };
            let Ok(permit) = tx.try_reserve() else {
                return false;
            };
            let mut packets = packet_pool
                .lock()
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(PREALLOCATED_PACKETS_PER_FRAME));
            // There is one producer per stream. Commit the wire ID only after packetization.
            let frame_id = output_state.frame_counter.load(Ordering::Relaxed) as u32;
            let packet_count = match FramePacketizer::packetize_into_pool(
                unit.session_id,
                frame_id,
                unit.timestamp_us,
                unit.keyframe,
                unit.bytes,
                core_protocol::DEFAULT_MAX_PAYLOAD_SIZE,
                &mut packets,
            ) {
                Ok(n) if n > 0 => n,
                failure => {
                    let _ = packet_pool_tx_capture.try_send(packets);
                    tracing::warn!(?failure, "discarded invalid video unit");
                    return false;
                }
            };
            tracing::trace!(
                frame_id,
                pts_us = unit.timestamp_us,
                encode_us = unit.encode_us,
                bytes = unit.bytes.len(),
                keyframe = unit.keyframe,
                "encoded"
            );
            output_state.frame_counter.fetch_add(1, Ordering::Relaxed);
            permit.send(OutgoingVideoFrame {
                generation: unit.generation,
                session_id: unit.session_id,
                frame_id,
                packet_count,
                packets,
                target_addr,
            });
            true
        });

        let state_capture = Arc::clone(&self.state);
        let injector_frame = Arc::clone(&self.input_injector);
        let output_supervisor = Arc::clone(&output);
        let on_frame: FrameCallback = Arc::new(move |texture, device, width, height, backend| {
            let timestamp_us = stream_start_instant.elapsed().as_micros() as u64;
            let Some(mut slot) = encoder_clone.try_lock() else {
                return Ok(());
            };
            if capture_paused_clone.load(Ordering::Acquire) {
                return Ok(());
            }
            // SAFETY: Both capture backends lend the device and texture only for this callback.
            let frame = unsafe {
                CaptureFrame::borrow(
                    &texture,
                    &device,
                    (width, height),
                    backend == CaptureBackend::Wgc,
                )?
            };
            if slot.bind(&frame)? {
                state_capture.display_width.store(width, Ordering::Relaxed);
                state_capture
                    .display_height
                    .store(height, Ordering::Relaxed);
                sync_injector_region(
                    &injector_frame,
                    state_capture.target_monitor_index.load(Ordering::Relaxed),
                    width,
                    height,
                );
                state_capture.capture_primed.store(true, Ordering::Release);
            }
            let session_id = state_capture.session_id.load(Ordering::Acquire);
            if session_id == 0 || send_capacity.capacity() == 0 {
                let mut last_retain = last_idle_retain_at.lock();
                if last_retain.elapsed() >= Duration::from_millis(250) {
                    slot.retain(&frame);
                    *last_retain = Instant::now();
                }
                return Ok(());
            }
            let settings = Settings {
                codec: *state_capture.selected_codec.read(),
                fps: state_capture.target_fps.load(Ordering::Relaxed),
                bitrate_kbps: video_budget(&state_capture),
            };
            if frame.reusable && !slot.admit(session_id, settings.fps, timestamp_us) {
                return Ok(());
            }
            let refresh = state_capture.force_keyframe.swap(false, Ordering::AcqRel);
            let info = FrameInfo {
                session_id,
                timestamp_us,
                refresh,
                settings,
            };
            match slot.submit(&frame, info, &output) {
                Ok(()) => {
                    *last_capture_frame_at_cb.lock() = Instant::now();
                }
                Err(error) => {
                    if refresh || !matches!(error, EncodeError::Busy) {
                        state_capture.force_keyframe.store(true, Ordering::Release);
                    }
                    if !matches!(error, EncodeError::Busy) {
                        tracing::warn!(%error,"video submission failed");
                    }
                }
            }
            Ok(())
        });

        // Запуск начальной сессии захвата (WGC с автоматическим отказоустойчивым переключением на DXGI)
        let initial_monitor = self.state.target_monitor_index.load(Ordering::Relaxed);
        let initial_cursor = self.state.local_cursor_enabled.load(Ordering::Relaxed);

        let mut capture_session: Option<ScreenCaptureSession> = match start_capture_blocking(
            initial_monitor,
            !initial_cursor,
            false,
            Arc::clone(&self.state.target_fps),
            Arc::clone(&on_frame),
        )
        .await
        {
            Ok(sess) => Some(sess),
            Err(e) => {
                self.state.is_running.store(false, Ordering::SeqCst);
                self.input_injector.release_all();
                capture_paused.store(true, Ordering::SeqCst);
                reset_video(&video).await;
                drop(on_frame);
                drop(sender_tx);
                shutdown_tasks_and_threads(
                    [stun_task, discovery_task, control_task, watchdog_task],
                    audio_capture,
                    [hole_punch_thread, video_sender_thread, nack_thread],
                )
                .await;
                return Err(Box::new(e));
            }
        };

        let (init_backend, init_w, init_h) = {
            let sess = capture_session.as_ref().expect("just initialized");
            (sess.backend, sess.width, sess.height)
        };

        self.state.display_width.store(init_w, Ordering::Relaxed);
        self.state.display_height.store(init_h, Ordering::Relaxed);
        sync_injector_region_blocking(&self.input_injector, initial_monitor, init_w, init_h).await;

        tracing::info!(
            "Сессия захвата экрана запущена [{:?}, монитор #{}]: разрешение дисплея {}x{}",
            init_backend,
            initial_monitor,
            init_w,
            init_h
        );

        // Цикл наблюдения за переключением мониторов, приватным дисплеем, закрытием WGC и восстановлением захвата
        let mut current_monitor = initial_monitor;
        let mut saved_physical_monitor = initial_monitor;
        let mut current_cursor = initial_cursor;
        let mut capture_dead = false;
        let mut next_capture_retry = Instant::now();
        let mut last_capture_started_at = Instant::now();
        let mut last_wake_pulse = Instant::now() - Duration::from_secs(30);
        let supervisor_state = Arc::clone(&self.state);
        let supervisor_injector = Arc::clone(&self.input_injector);
        let control_socket_ack = Arc::clone(&control_socket);
        let virtual_display = Arc::new(parking_lot::Mutex::new(VirtualDisplayManager::default()));

        let mut timer = None;
        loop {
            let should_stop = tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Получен сигнал завершения (Ctrl+C). Остановка сервера...");
                    true
                }
                _ = supervisor_state.privacy_notify.notified() => false,
                _ = supervisor_state.keyframe_notify.notified() => false,
                _ = tokio::time::sleep(Duration::from_millis(100)) => false,
            };
            if should_stop || !supervisor_state.is_running.load(Ordering::Relaxed) {
                break;
            }

            let active_sid_now = supervisor_state.session_id.load(Ordering::Acquire);
            if active_sid_now != 0
                && !capture_paused.load(Ordering::Acquire)
                && supervisor_state.force_keyframe.load(Ordering::Acquire)
                && last_capture_frame_at.lock().elapsed() >= Duration::from_millis(80)
                && sender_tx.capacity() > 0
            {
                let settings = Settings {
                    codec: *supervisor_state.selected_codec.read(),
                    fps: supervisor_state.target_fps.load(Ordering::Relaxed),
                    bitrate_kbps: video_budget(&supervisor_state),
                };
                let info = FrameInfo {
                    session_id: active_sid_now,
                    timestamp_us: stream_start_instant.elapsed().as_micros() as u64,
                    refresh: true,
                    settings,
                };
                let video_for_refresh = Arc::clone(&video);
                let output_for_refresh = Arc::clone(&output_supervisor);
                let state_for_refresh = Arc::clone(&supervisor_state);
                let last_frame_at_for_refresh = Arc::clone(&last_capture_frame_at);
                let _ = tokio::task::spawn_blocking(move || {
                    let Some(mut slot) = video_for_refresh.try_lock() else {
                        return;
                    };
                    if !slot.has_last_frame()
                        || state_for_refresh.session_id.load(Ordering::Acquire) != info.session_id
                    {
                        return;
                    }
                    if !state_for_refresh
                        .force_keyframe
                        .swap(false, Ordering::AcqRel)
                    {
                        return;
                    }
                    match slot.resubmit_last(info, &output_for_refresh) {
                        Ok(()) => {
                            *last_frame_at_for_refresh.lock() = Instant::now();
                        }
                        Err(error) => {
                            state_for_refresh
                                .force_keyframe
                                .store(true, Ordering::Release);
                            if !matches!(error, EncodeError::Busy) {
                                tracing::warn!(%error, "static desktop refresh encode failed");
                            }
                        }
                    }
                })
                .await;
            }
            if active_sid_now != 0 && last_wake_pulse.elapsed() >= Duration::from_secs(25) {
                // Сбрасываем таймеры сна и отключения экрана Windows на период активного стрима
                // (без ES_CONTINUOUS, чтобы не зависеть от миграции tokio-задачи между потоками).
                // SAFETY: Win32 SetThreadExecutionState with system/display required flags is thread-safe.
                unsafe {
                    windows::Win32::System::Power::SetThreadExecutionState(
                        windows::Win32::System::Power::ES_SYSTEM_REQUIRED
                            | windows::Win32::System::Power::ES_DISPLAY_REQUIRED,
                    );
                }
                last_wake_pulse = Instant::now();
            }
            if active_sid_now != 0 {
                timer.get_or_insert_with(|| core_transport::ScopedTimerPeriod::set(1));
            } else {
                timer.take();
            }
            if active_sid_now == 0 {
                if let Some(mut slot) = video.try_lock() {
                    if supervisor_state.session_id.load(Ordering::Acquire) == 0 {
                        slot.idle();
                    }
                }
            }

            // 0. Приватный виртуальный дисплей: запрос от клиента или авто-восстановление при отключении/таймауте
            let pending_privacy = supervisor_state.privacy_request.lock().take();
            let need_auto_restore =
                active_sid_now == 0 && virtual_display.lock().is_virtual_active();

            if need_auto_restore {
                tracing::info!(
                    "Сессия клиента завершена при активном виртуальном дисплее — восстанавливаем физические мониторы..."
                );
                capture_paused.store(true, Ordering::SeqCst);
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;
                tokio::time::sleep(Duration::from_millis(50)).await;

                let vd_clone = Arc::clone(&virtual_display);
                if let Err(err) =
                    tokio::task::spawn_blocking(move || vd_clone.lock().disable_privacy_display())
                        .await
                        .unwrap_or_else(|e| Err(format!("spawn_blocking: {e}")))
                {
                    tracing::error!("Ошибка авто-восстановления физических мониторов: {}", err);
                }
                supervisor_state
                    .privacy_display_enabled
                    .store(false, Ordering::SeqCst);
                let restored_mon = resolve_physical_monitor_index(saved_physical_monitor).await;
                supervisor_state
                    .target_monitor_index
                    .store(restored_mon, Ordering::SeqCst);
                current_monitor = restored_mon;
                capture_paused.store(false, Ordering::SeqCst);

                match start_capture_after_topology_change(
                    restored_mon,
                    !current_cursor,
                    Arc::clone(&self.state.target_fps),
                    Arc::clone(&on_frame),
                )
                .await
                {
                    Ok(sess) => {
                        supervisor_state
                            .display_width
                            .store(sess.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(sess.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            restored_mon,
                            sess.width,
                            sess.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        capture_session = Some(sess);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Не удалось сразу перезапустить захват на физическом мониторе #{}: {:?}",
                            restored_mon, e
                        );
                        capture_dead = true;
                        next_capture_retry = Instant::now() + Duration::from_millis(500);
                    }
                }
            } else if let Some(req) = pending_privacy {
                if req.session_id == active_sid_now && active_sid_now != 0 {
                    if req.enabled && !virtual_display.lock().is_virtual_active() {
                        saved_physical_monitor = current_monitor;
                    }

                    capture_paused.store(true, Ordering::SeqCst);
                    reset_video(&video).await;
                    stop_capture_blocking(capture_session.take()).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;

                    let vd_clone = Arc::clone(&virtual_display);
                    let switch_res = tokio::task::spawn_blocking(move || {
                        let mut mgr = vd_clone.lock();
                        if req.enabled {
                            mgr.enable_privacy_display(req.width, req.height, req.refresh_rate)
                                .map(|_| true)
                        } else {
                            mgr.disable_privacy_display().map(|_| false)
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("spawn_blocking failed: {e}")));

                    let (target_mon, privacy_active, ack_error) = match switch_res {
                        Ok(true) => {
                            supervisor_state
                                .privacy_display_enabled
                                .store(true, Ordering::SeqCst);
                            (0u32, true, None)
                        }
                        Ok(false) => {
                            supervisor_state
                                .privacy_display_enabled
                                .store(false, Ordering::SeqCst);
                            let mon = resolve_physical_monitor_index(saved_physical_monitor).await;
                            (mon, false, None)
                        }
                        Err(err) => {
                            let still_virtual = virtual_display.lock().is_virtual_active();
                            supervisor_state
                                .privacy_display_enabled
                                .store(still_virtual, Ordering::SeqCst);
                            let mon = if still_virtual {
                                0
                            } else {
                                resolve_physical_monitor_index(saved_physical_monitor).await
                            };
                            tracing::warn!("Ошибка переключения приватного дисплея: {}", err);
                            (mon, still_virtual, Some(err))
                        }
                    };

                    supervisor_state
                        .target_monitor_index
                        .store(target_mon, Ordering::SeqCst);
                    capture_paused.store(false, Ordering::SeqCst);

                    match start_capture_after_topology_change(
                        target_mon,
                        !current_cursor,
                        Arc::clone(&self.state.target_fps),
                        Arc::clone(&on_frame),
                    )
                    .await
                    {
                        Ok(new_session) => {
                            supervisor_state
                                .display_width
                                .store(new_session.width, Ordering::Relaxed);
                            supervisor_state
                                .display_height
                                .store(new_session.height, Ordering::Relaxed);
                            sync_injector_region_blocking(
                                &supervisor_injector,
                                target_mon,
                                new_session.width,
                                new_session.height,
                            )
                            .await;
                            current_monitor = target_mon;
                            capture_dead = false;
                            last_capture_started_at = Instant::now();
                            supervisor_state
                                .force_keyframe
                                .store(true, Ordering::SeqCst);
                            let (ack_w, ack_h) = supervisor_state
                                .stream_size
                                .read()
                                .fit((new_session.width, new_session.height));
                            send_privacy_ack(
                                &supervisor_state,
                                &control_socket_ack,
                                req.session_id,
                                privacy_active,
                                ack_w,
                                ack_h,
                                ack_error,
                            )
                            .await;
                            capture_session = Some(new_session);
                        }
                        Err(e) => {
                            tracing::error!(
                                "Не удалось запустить захват после переключения приватного дисплея: {:?}",
                                e
                            );
                            capture_dead = true;
                            next_capture_retry = Instant::now() + Duration::from_millis(500);
                            let cur_w = supervisor_state.display_width.load(Ordering::Relaxed);
                            let cur_h = supervisor_state.display_height.load(Ordering::Relaxed);
                            let err_msg =
                                ack_error.unwrap_or_else(|| format!("Ошибка захвата: {e:?}"));
                            send_privacy_ack(
                                &supervisor_state,
                                &control_socket_ack,
                                req.session_id,
                                privacy_active,
                                cur_w,
                                cur_h,
                                Some(err_msg),
                            )
                            .await;
                        }
                    }
                }
            }

            // 1. Обработка неожиданного закрытия WGC (on_closed) с автоперезапуском / failover на DXGI
            if capture_session
                .as_ref()
                .is_some_and(ScreenCaptureSession::is_closed)
            {
                let was_wgc = capture_session
                    .as_ref()
                    .is_some_and(|s| s.backend == CaptureBackend::Wgc);
                let force_dxgi =
                    was_wgc && last_capture_started_at.elapsed() < Duration::from_secs(3);
                tracing::warn!(
                    "Сессия захвата экрана закрыта (on_closed). Перезапуск на мониторе #{} (force_dxgi={})...",
                    current_monitor,
                    force_dxgi
                );

                capture_paused.store(true, Ordering::SeqCst);
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                capture_paused.store(false, Ordering::SeqCst);

                match start_capture_blocking(
                    current_monitor,
                    !current_cursor,
                    force_dxgi,
                    Arc::clone(&self.state.target_fps),
                    Arc::clone(&on_frame),
                )
                .await
                {
                    Ok(restarted) => {
                        supervisor_state
                            .display_width
                            .store(restarted.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(restarted.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            current_monitor,
                            restarted.width,
                            restarted.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        last_capture_started_at = Instant::now();
                        capture_dead = false;
                        tracing::info!(
                            "Захват восстановлен после on_closed [{:?}, монитор #{}]: {}x{}",
                            restarted.backend,
                            current_monitor,
                            restarted.width,
                            restarted.height
                        );
                        capture_session = Some(restarted);
                    }
                    Err(e) => {
                        tracing::error!(
                            "Не удалось перезапустить захват после on_closed: {:?}. Запланирована повторная попытка.",
                            e
                        );
                        capture_dead = true;
                        next_capture_retry = Instant::now() + Duration::from_secs(1);
                    }
                }
            }

            // 2. Динамическое переключение монитора или режима курсора
            let target_monitor = supervisor_state
                .target_monitor_index
                .load(Ordering::Relaxed);
            let target_cursor = supervisor_state
                .local_cursor_enabled
                .load(Ordering::Relaxed);

            if target_monitor != current_monitor || target_cursor != current_cursor {
                tracing::info!(
                    "Динамическое переключение источника захвата: монитор #{} -> #{}, аппаратный курсор клиента: {} -> {}",
                    current_monitor, target_monitor, current_cursor, target_cursor
                );
                // Сначала приостанавливаем обработку кадров и сбрасываем кодировщик, пока D3D11 устройство и
                // текстуры активной сессии захвата ещё живы (иначе nvEncUnregisterResource попадёт на освобождённые ресурсы)
                capture_paused.store(true, Ordering::SeqCst);
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;

                // Даем 50 мс для полного завершения потока WGC и освобождения ресурсов GPU
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Проверяем актуальный целевой монитор после паузы (на случай серии нажатий)
                let target_monitor = supervisor_state
                    .target_monitor_index
                    .load(Ordering::Relaxed);
                let target_cursor = supervisor_state
                    .local_cursor_enabled
                    .load(Ordering::Relaxed);

                capture_paused.store(false, Ordering::SeqCst);
                match start_capture_blocking(
                    target_monitor,
                    !target_cursor,
                    false,
                    Arc::clone(&self.state.target_fps),
                    Arc::clone(&on_frame),
                )
                .await
                {
                    Ok(new_session) => {
                        supervisor_state
                            .display_width
                            .store(new_session.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(new_session.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            target_monitor,
                            new_session.width,
                            new_session.height,
                        )
                        .await;
                        current_monitor = target_monitor;
                        current_cursor = target_cursor;
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        tracing::info!(
                            "Захват успешно переключен на монитор #{} [{:?}]: {}x{}",
                            target_monitor,
                            new_session.backend,
                            new_session.width,
                            new_session.height
                        );

                        // Отправляем подтверждение клиенту о новом мониторе и его разрешении на control endpoint
                        let client_target = *supervisor_state.client_control_endpoint.read();
                        if let Some(target_addr) = client_target {
                            let active_sid = supervisor_state.session_id.load(Ordering::Relaxed);
                            let (width, height) = supervisor_state
                                .stream_size
                                .read()
                                .fit((new_session.width, new_session.height));
                            let ack = ControlMessage::SwitchMonitorAck {
                                session_id: active_sid,
                                monitor_index: target_monitor,
                                width,
                                height,
                            };
                            if let Ok(ack_pkt) = ack.to_packet() {
                                let _ = control_socket_ack.send_to(&ack_pkt, target_addr).await;
                            }
                        }

                        capture_session = Some(new_session);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Не удалось переключить монитор на #{}: {:?}. Возврат к монитору #{}",
                            target_monitor,
                            e,
                            current_monitor
                        );
                        supervisor_state
                            .target_monitor_index
                            .store(current_monitor, Ordering::Relaxed);
                        match start_capture_blocking(
                            current_monitor,
                            !current_cursor,
                            false,
                            Arc::clone(&self.state.target_fps),
                            Arc::clone(&on_frame),
                        )
                        .await
                        {
                            Ok(fallback_session) => {
                                supervisor_state
                                    .display_width
                                    .store(fallback_session.width, Ordering::Relaxed);
                                supervisor_state
                                    .display_height
                                    .store(fallback_session.height, Ordering::Relaxed);
                                sync_injector_region_blocking(
                                    &supervisor_injector,
                                    current_monitor,
                                    fallback_session.width,
                                    fallback_session.height,
                                )
                                .await;
                                capture_dead = false;
                                last_capture_started_at = Instant::now();
                                capture_session = Some(fallback_session);
                            }
                            Err(fallback_err) => {
                                tracing::error!(
                                    "Сбой возврата захвата на монитор #{}: {:?}. Включён режим периодического восстановления.",
                                    current_monitor,
                                    fallback_err
                                );
                                capture_dead = true;
                                next_capture_retry = Instant::now() + Duration::from_secs(1);
                                capture_session = None;
                            }
                        }
                    }
                }
            } else if capture_dead && Instant::now() >= next_capture_retry {
                // 3. Периодическое восстановление захвата при временной потере всех источников
                match start_capture_blocking(
                    current_monitor,
                    !current_cursor,
                    false,
                    Arc::clone(&self.state.target_fps),
                    Arc::clone(&on_frame),
                )
                .await
                {
                    Ok(recovered) => {
                        supervisor_state
                            .display_width
                            .store(recovered.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(recovered.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            current_monitor,
                            recovered.width,
                            recovered.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        tracing::info!(
                            "Захват экрана восстановлен после сбоя [{:?}, монитор #{}]: {}x{}",
                            recovered.backend,
                            current_monitor,
                            recovered.width,
                            recovered.height
                        );
                        capture_session = Some(recovered);
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Повторная попытка восстановления захвата (монитор #{}) не удалась: {:?}",
                            current_monitor,
                            e
                        );
                        next_capture_retry = Instant::now() + Duration::from_secs(2);
                    }
                }
            }
        }

        self.state.is_running.store(false, Ordering::SeqCst);
        if let Some((sid, addr)) = retire_for_shutdown(&self.state) {
            let notice = ControlMessage::Disconnect {
                session_id: sid,
                reason: "host_stopped".into(),
            };
            if let Ok(packet) = notice.to_packet() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(100),
                    control_socket_ack.send_to(&packet, addr),
                )
                .await;
            }
        }
        self.input_injector.release_all();
        // Явный порядок остановки: сначала запрещаем создание новых сессий кодирования и уничтожаем
        // текущий кодировщик ДО остановки capture_session (чтобы не зависеть от обратного порядка Drop).
        capture_paused.store(true, Ordering::SeqCst);
        reset_video(&video).await;
        stop_capture_blocking(capture_session.take()).await;
        if virtual_display.lock().is_virtual_active() {
            let vd_shutdown = Arc::clone(&virtual_display);
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(err) = vd_shutdown.lock().disable_privacy_display() {
                    tracing::error!(
                        "Ошибка восстановления физических мониторов при остановке сервера: {}",
                        err
                    );
                }
            })
            .await;
        }
        self.state
            .privacy_display_enabled
            .store(false, Ordering::SeqCst);
        // Освобождаем последний отправитель video-sender канала (on_frame + sender_tx) до join.
        drop(on_frame);
        drop(sender_tx);
        shutdown_tasks_and_threads(
            [stun_task, discovery_task, control_task, watchdog_task],
            audio_capture,
            [hole_punch_thread, video_sender_thread, nack_thread],
        )
        .await;
        self.input_injector.release_all();
        drop(paced_sender);
        drop(control_socket_ack);
        drop(control_socket);
        drop(video_socket);
        tracing::info!("Сервер Remote-Ward успешно остановлен.");

        Ok(())
    }
}

/// Сравнение двух 64-битных токенов за постоянное время (защита от timing-атак).
#[inline(never)]
fn constant_time_eq_u64(a: u64, b: u64) -> bool {
    let mut diff = std::hint::black_box(a ^ b);
    diff |= diff >> 32;
    diff |= diff >> 16;
    diff |= diff >> 8;
    diff |= diff >> 4;
    diff |= diff >> 2;
    diff |= diff >> 1;
    (diff & 1) == 0
}

/// Криптостойкая генерация ненулевого `u64` через `getrandom::getrandom`.
fn generate_nonzero_random_u64() -> Result<u64, String> {
    let mut buf = [0u8; 8];
    for _ in 0..16 {
        getrandom::getrandom(&mut buf).map_err(|e| format!("getrandom failed: {e}"))?;
        let val = u64::from_le_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
    Err("CSPRNG repeatedly produced zero".to_string())
}

fn parse_auth_token_from_json(content: &str) -> Option<u64> {
    let obj: serde_json::Value = serde_json::from_str(content).ok()?;
    let token = obj
        .get("host_auth_token")
        .or_else(|| obj.get("auth_token"))?;
    token
        .as_u64()
        .filter(|n| *n != 0)
        .or_else(|| HostConfig::parse_auth_token_str(token.as_str()?))
}

fn active_pong(
    state: &ServerState,
    src: SocketAddr,
    session_id: u64,
    sequence: u32,
    send_timestamp_us: u64,
) -> Option<ControlMessage> {
    let _guard = state.session_lifecycle_lock.lock();
    (state.is_running.load(Ordering::Acquire)
        && session_id != 0
        && session_id == state.session_id.load(Ordering::Acquire)
        && is_exact_endpoint(*state.client_control_endpoint.read(), src))
    .then_some(ControlMessage::Pong {
        session_id,
        sequence,
        send_timestamp_us,
    })
}

fn retire_for_shutdown(state: &ServerState) -> Option<(u64, SocketAddr)> {
    let _guard = state.session_lifecycle_lock.lock();
    let sid = state.session_id.swap(0, Ordering::AcqRel);
    let addr = state.client_control_endpoint.write().take();
    *state.client_endpoint.write() = None;
    *state.virtual_mic.lock() = None;
    addr.filter(|_| sid != 0).map(|addr| (sid, addr))
}

fn is_exact_endpoint(endpoint: Option<SocketAddr>, src: SocketAddr) -> bool {
    endpoint.is_some_and(|ep| ep == src)
}

/// Проверка допуска пакета `HOLE_PUNCH` на видеосокет:
/// требуется активная сессия (`expected_sid != 0`), установленный `client_control_endpoint`,
/// совпадение IP и точное совпадение `session_id`.
fn should_accept_hole_punch(
    expected_sid: u64,
    packet_sid: u64,
    client_control_endpoint: Option<SocketAddr>,
    src: SocketAddr,
) -> bool {
    if expected_sid == 0 || packet_sid != expected_sid {
        return false;
    }
    match client_control_endpoint {
        Some(ctrl) => src.ip() == ctrl.ip(),
        None => false,
    }
}

/// Проверка допуска `ClientHello`: ненулевой токен (constant-time) и отсутствие чужой активной сессии.
fn should_accept_client_hello(
    expected_token: u64,
    client_token: u64,
    existing_ctrl: Option<SocketAddr>,
    src: SocketAddr,
    last_activity_elapsed: Duration,
) -> Result<(), &'static str> {
    if expected_token == 0 || !constant_time_eq_u64(client_token, expected_token) {
        return Err("неверный или пустой auth_token");
    }

    let can_accept = match existing_ctrl {
        None => true,
        Some(existing) if existing == src => true,
        Some(_) => last_activity_elapsed > Duration::from_millis(2000),
    };
    if !can_accept {
        return Err("уже есть активная сессия");
    }

    Ok(())
}

fn get_broadcast_targets(local_ip: &str) -> Vec<SocketAddr> {
    let mut targets = vec![
        SocketAddr::from(([255, 255, 255, 255], core_protocol::DISCOVERY_PORT)),
        SocketAddr::from(([127, 0, 0, 1], core_protocol::DISCOVERY_PORT)),
    ];
    if let Ok(ip) = local_ip.parse::<std::net::Ipv4Addr>() {
        let o = ip.octets();
        let subnet_bcast = std::net::Ipv4Addr::new(o[0], o[1], o[2], 255);
        targets.push(SocketAddr::from((
            subnet_bcast,
            core_protocol::DISCOVERY_PORT,
        )));
    }
    targets
}

async fn reset_video(video: &Arc<Mutex<Pipeline>>) {
    let video = video.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || video.lock().reset()).await {
        tracing::error!(%e,"encoder reset");
    }
}

fn video_budget(state: &ServerState) -> u32 {
    let streams = state.host_audio_enabled.load(Ordering::Relaxed) as u32
        + state.virtual_mic.lock().is_some() as u32;
    state
        .target_bitrate_kbps
        .load(Ordering::Relaxed)
        .saturating_sub(streams * crate::audio::WIRE_KBPS)
        .max(1)
}

/// Атомарно завершает устаревшую сессию клиента по таймауту (защита от TOCTOU-гонки с новым `ClientHello`).
fn try_expire_session_atomic(state: &ServerState, timed_out_sid: u64, timeout: Duration) -> bool {
    let _session_guard = state.session_lifecycle_lock.lock();
    if state.last_client_activity.lock().elapsed() <= timeout {
        return false;
    }

    if timed_out_sid != 0 {
        if state
            .session_id
            .compare_exchange(timed_out_sid, 0, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
    } else if state.session_id.load(Ordering::Acquire) != 0 {
        return false;
    }

    *state.client_endpoint.write() = None;
    *state.client_control_endpoint.write() = None;
    *state.virtual_mic.lock() = None;
    reset_session_congestion(state);
    true
}

#[inline]
fn clamp_target_fps(fps: u32) -> u32 {
    fps.clamp(core_protocol::MIN_FPS, core_protocol::MAX_FPS)
}

#[inline]
fn negotiate_client_fps(requested_fps: u32, fallback_fps: u32) -> u32 {
    if requested_fps > 0 {
        clamp_target_fps(requested_fps)
    } else {
        clamp_target_fps(fallback_fps)
    }
}

fn reset_session_congestion(state: &ServerState) {
    start_congestion(state, state.initial_bitrate_kbps);
}

fn start_congestion(state: &ServerState, initial_bitrate: u32) {
    let cc_config = CongestionConfig {
        initial_bitrate_kbps: initial_bitrate,
        max_bitrate_kbps: initial_bitrate,
        ..Default::default()
    };
    *state.congestion.write() = CongestionController::new(cc_config);
    state
        .target_bitrate_kbps
        .store(initial_bitrate, Ordering::SeqCst);
}

async fn resolve_physical_monitor_index(preferred: u32) -> u32 {
    let count = tokio::task::spawn_blocking(ScreenCaptureSession::enumerate_monitors)
        .await
        .ok()
        .and_then(|res| res.ok())
        .map(|list| list.len() as u32)
        .unwrap_or(1)
        .max(1);
    preferred % count
}

async fn start_capture_after_topology_change(
    monitor_index: u32,
    with_cursor: bool,
    target_fps: Arc<AtomicU32>,
    on_frame: FrameCallback,
) -> Result<ScreenCaptureSession, host_capture::CaptureError> {
    let mut last_err = None;
    for attempt in 0..6 {
        match start_capture_blocking(
            monitor_index,
            with_cursor,
            false,
            Arc::clone(&target_fps),
            Arc::clone(&on_frame),
        )
        .await
        {
            Ok(sess) => return Ok(sess),
            Err(err) => {
                last_err = Some(err);
                if attempt < 5 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }
    }
    Err(last_err.expect("at least one attempt ran"))
}

async fn send_privacy_ack(
    state: &ServerState,
    socket: &core_transport::secure::Control,
    session_id: u64,
    enabled: bool,
    width: u32,
    height: u32,
    error: Option<String>,
) {
    let Some(target_addr) = *state.client_control_endpoint.read() else {
        return;
    };
    let ack = ControlMessage::PrivacyDisplayAck {
        session_id,
        enabled,
        width,
        height,
        error,
    };
    if let Ok(pkt) = ack.to_packet() {
        let _ = socket.send_to(&pkt, target_addr).await;
    }
}

async fn start_capture_blocking(
    monitor_index: u32,
    with_cursor: bool,
    force_dxgi: bool,
    target_fps: Arc<AtomicU32>,
    on_frame: FrameCallback,
) -> Result<ScreenCaptureSession, host_capture::CaptureError> {
    tokio::task::spawn_blocking(move || {
        ScreenCaptureSession::start_with_backend_rate(
            monitor_index as usize,
            with_cursor,
            force_dxgi,
            Some(target_fps),
            on_frame,
        )
    })
    .await
    .map_err(|e| {
        host_capture::CaptureError::InitializationFailed(format!("spawn_blocking failed: {e}"))
    })?
}

async fn stop_capture_blocking(session: Option<ScreenCaptureSession>) {
    if let Some(mut sess) = session {
        let _ = tokio::task::spawn_blocking(move || {
            sess.stop();
        })
        .await;
    }
}

async fn sync_injector_region_blocking(
    injector: &Arc<WindowsInputInjector>,
    monitor_index: u32,
    fallback_w: u32,
    fallback_h: u32,
) {
    let inj = Arc::clone(injector);
    let _ = tokio::task::spawn_blocking(move || {
        sync_injector_region(&inj, monitor_index, fallback_w, fallback_h);
    })
    .await;
}

async fn shutdown_tasks_and_threads<const T: usize, const H: usize>(
    tasks: [tokio::task::JoinHandle<()>; T],
    audio_capture: Option<crate::audio_capture::WasapiAudioCapture>,
    threads: [std::thread::JoinHandle<()>; H],
) {
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let _ = tokio::task::spawn_blocking(move || {
        drop(audio_capture);
        for handle in threads {
            let _ = handle.join();
        }
    })
    .await;
}

fn sync_injector_region(
    injector: &WindowsInputInjector,
    monitor_index: u32,
    fallback_w: u32,
    fallback_h: u32,
) {
    if let Some((ox, oy, w, h)) = ScreenCaptureSession::monitor_region(monitor_index as usize) {
        injector.update_region(ox, oy, w, h);
    } else {
        injector.update_region(0, 0, fallback_w, fallback_h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                42,
                60,
                (Some(2000), StreamSize::Native)
            ),
            Err("waiting for capture device")
        );
        for invalid_rate in [0, 999, 100_001, u32::MAX] {
            assert_eq!(
                prepare_session(
                    &state,
                    &slot,
                    &h,
                    src,
                    42,
                    60,
                    (Some(invalid_rate), StreamSize::Native)
                ),
                Err("invalid video rate")
            );
        }
        h.protocol_version += 1;
        assert_eq!(
            prepare_session(
                &state,
                &slot,
                &h,
                src,
                42,
                60,
                (Some(2000), StreamSize::Native)
            ),
            Err("incompatible protocol")
        );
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
                    42,
                    clamped,
                    (Some(10_000), StreamSize::Native)
                ),
                Err("waiting for capture device"),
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
                42,
                5,
                (Some(10_000), StreamSize::Native)
            ),
            Err("invalid frame rate")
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

        // После таймаута (>2000 мс) — допуск нового клиента с валидным токеном
        assert!(should_accept_client_hello(
            token,
            token,
            Some(client_a),
            client_b,
            Duration::from_millis(2500)
        )
        .is_ok());

        // Строгая проверка exact SocketAddr для input/control
        assert!(is_exact_endpoint(Some(client_a), client_a));
        assert!(!is_exact_endpoint(Some(client_a), client_a_other_port));
        assert!(!is_exact_endpoint(Some(client_a), client_b));
        assert!(!is_exact_endpoint(None, client_a));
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
        assert!(!try_expire_session_atomic(
            &state,
            stale_snapshot,
            Duration::from_millis(2000)
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 222);
        assert_eq!(*state.client_endpoint.read(), Some(ep_new));
        assert_eq!(*state.client_control_endpoint.read(), Some(ep_new));

        // Даже если last_client_activity снова устареет, снимок 111 не пройдёт compare_exchange против 222
        *state.last_client_activity.lock() = Instant::now() - Duration::from_millis(2500);
        assert!(!try_expire_session_atomic(
            &state,
            stale_snapshot,
            Duration::from_millis(2000)
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 222);

        // А с актуальным снимком 222 и истекшей активностью сессия корректно завершается
        let current_snapshot = state.session_id.load(Ordering::Acquire);
        assert!(try_expire_session_atomic(
            &state,
            current_snapshot,
            Duration::from_millis(2000)
        ));
        assert_eq!(state.session_id.load(Ordering::SeqCst), 0);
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
            start_congestion(&state, rate);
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
}
