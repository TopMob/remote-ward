use parking_lot::{Mutex, RwLock};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

use core_protocol::{
    ControlMessage, FramePacketizer, InputEvent, InputPacket, KeyboardStats, ServerHello,
    VideoCodec, PROTOCOL_VERSION,
};
use core_transport::{CongestionConfig, CongestionController, PacedSender};
use host_capture::{CaptureBackend, ScreenCaptureSession};
use host_encode::NvencEncoder;
use host_input::WindowsInputInjector;

/// Owned by the control receive loop. Only authorized keyboard packets count.
#[derive(Default)]
struct KeyboardMonitor {
    stats: KeyboardStats,
    last_report: Option<Instant>,
}

impl KeyboardMonitor {
    fn record(&mut self, event: &InputEvent, result: &Result<(), host_input::InputError>) {
        if !matches!(event, InputEvent::Keyboard { .. }) {
            return;
        }
        self.stats.received += 1;
        match result {
            Ok(()) => self.stats.injected += 1,
            Err(host_input::InputError::SendInputFailed { error_code, .. }) => {
                self.stats.failed += 1;
                self.stats.last_error = *error_code;
            }
            Err(host_input::InputError::InvalidParameters(_)) => self.stats.rejected += 1,
        }
    }

    fn report(&mut self, session_id: u64, now: Instant) -> Option<ControlMessage> {
        if self
            .last_report
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return None;
        }
        self.last_report = Some(now);
        Some(ControlMessage::KeyboardStats {
            session_id,
            stats: self.stats,
        })
    }
}

type FrameCallback = Arc<
    dyn Fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            u32,
            u32,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

pub struct HostConfig {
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
    pub fn resolve_auth_token() -> u64 {
        if let Ok(env_val) = std::env::var("REMOTE_WARD_TOKEN") {
            if let Some(token) = Self::parse_auth_token_str(&env_val) {
                return token;
            }
        }

        if let Ok(content) = std::fs::read_to_string("remote_ward_config.json") {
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
            video_port: 48000,
            control_port: 48001,
            bitrate_kbps: 45_000, // 45 Мбит/с для кристальной четкости в динамике без "мыла"
            fps: 60,
            preferred_codec: VideoCodec::H264, // H.264 по умолчанию для гарантированной аппаратной совместимости
            monitor_index: 0,
            auth_token: Self::resolve_auth_token(),
        }
    }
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
    pub frame_counter: Arc<AtomicU64>,
    pub initial_bitrate_kbps: u32,
    pub target_bitrate_kbps: Arc<AtomicU32>,
    pub target_fps: Arc<AtomicU32>,
    pub display_width: Arc<AtomicU32>,
    pub display_height: Arc<AtomicU32>,
    pub target_monitor_index: Arc<AtomicU32>,
    pub local_cursor_enabled: Arc<AtomicBool>,
    pub congestion: Arc<RwLock<CongestionController>>,
}

pub struct RemoteWardHost {
    config: HostConfig,
    state: Arc<ServerState>,
    input_injector: Arc<WindowsInputInjector>,
}

impl RemoteWardHost {
    pub fn new(config: HostConfig) -> Self {
        let initial_bitrate = config.bitrate_kbps;
        let cc_config = CongestionConfig {
            initial_bitrate_kbps: initial_bitrate,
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
            frame_counter: Arc::new(AtomicU64::new(0)),
            initial_bitrate_kbps: initial_bitrate,
            target_bitrate_kbps: Arc::new(AtomicU32::new(initial_bitrate)),
            target_fps: Arc::new(AtomicU32::new(config.fps)),
            display_width: Arc::new(AtomicU32::new(0)),
            display_height: Arc::new(AtomicU32::new(0)),
            target_monitor_index: Arc::new(AtomicU32::new(config.monitor_index)),
            local_cursor_enabled: Arc::new(AtomicBool::new(false)),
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
    }

    /// Запуск управляющего и потокового сервера
    pub async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let gpu_name = tokio::task::spawn_blocking(host_capture::DxgiCapturer::enumerate_adapters)
            .await
            .ok()
            .and_then(|res| res.ok())
            .and_then(|mut list| list.drain(..).next().map(|a| a.description))
            .unwrap_or_else(|| "NVIDIA GPU (NVENC)".to_string());

        tracing::info!("============================================================");
        tracing::info!(
            "       ЗАПУСК СЕРВЕРА REMOTE-WARD НА ХОСТЕ ({})       ",
            gpu_name
        );
        tracing::info!(
            "       AUTH TOKEN (REMOTE_WARD_TOKEN): {:016x}       ",
            self.config.auth_token
        );
        tracing::info!("============================================================");
        if self.config.auth_token == 0 {
            tracing::warn!(
                "auth_token хоста равен 0 — все входящие ClientHello будут отклонены до задания ненулевого токена"
            );
        }

        // 1. Создаем сокет для управления и ввода с оптимизацией буферов и QoS DSCP
        let control_socket =
            Arc::new(UdpSocket::bind(format!("0.0.0.0:{}", self.config.control_port)).await?);
        core_transport::optimize_udp_socket(&control_socket);
        tracing::info!(
            "Управляющий сокет (Control & Input) слушает на порту {} с QoS DSCP 46",
            self.config.control_port
        );

        // Определение публичного адреса хоста через STUN без конкуренции на recv_from(control_socket):
        // задача только отправляет STUN Binding Request, а ответ читает единый цикл control_task
        let (stun_request, stun_tx_id) = core_transport::build_binding_request();
        let stun_task = {
            let stun_socket = Arc::clone(&control_socket);
            let public_endpoint_state = Arc::clone(&self.state.public_endpoint);
            let is_running_stun = Arc::clone(&self.state.is_running);
            tokio::spawn(async move {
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
        let discovery_task = {
            let is_running_discovery = Arc::clone(&self.state.is_running);
            let control_port = self.config.control_port;
            let video_port = self.config.video_port;
            let fps = self.config.fps;
            let display_w_atomic = Arc::clone(&self.state.display_width);
            let display_h_atomic = Arc::clone(&self.state.display_height);
            let gpu_name_beacon = gpu_name.clone();

            tokio::spawn(async move {
                let broadcast_sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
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
                let local_ip = core_transport::get_local_ip()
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

        // 2. Создаем сокет для видеопотока с буфером 4 МБ для защиты от сброса пакетов ОС и QoS
        let video_socket_raw =
            std::net::UdpSocket::bind(format!("0.0.0.0:{}", self.config.video_port))?;
        let _ = video_socket_raw.set_read_timeout(Some(Duration::from_millis(200)));
        let sock_ref = socket2::SockRef::from(&video_socket_raw);
        let _ = sock_ref.set_send_buffer_size(4 * 1024 * 1024);
        let _ = sock_ref.set_recv_buffer_size(4 * 1024 * 1024);
        let _ = sock_ref.set_tos(0xB8); // DSCP 46 (Expedited Forwarding для приоритета WMM в роутерах)
        let video_socket = Arc::new(video_socket_raw);
        tracing::info!(
            "Видеосокет (UDP Stream) открыт на порту {} с буфером SO_SNDBUF 4 МБ и QoS DSCP 46",
            self.config.video_port
        );

        // Фоновый поток сопряжения видеоканала (Hole Punch / NAT traversal)
        let hole_punch_thread = {
            let video_socket_punch = Arc::clone(&video_socket);
            let state_punch = Arc::clone(&self.state);
            std::thread::Builder::new()
                .name("hole-punch".into())
                .spawn(move || {
                    let mut punch_buf = [0u8; 128];
                    while state_punch.is_running.load(Ordering::Relaxed) {
                        if let Ok((len, src)) = video_socket_punch.recv_from(&mut punch_buf) {
                            if len >= core_protocol::DatagramHeader::SIZE {
                                if let Ok((hdr, _)) =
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

        // Фоновая задача обработки управляющих сообщений и ввода
        let control_task = {
            let socket = Arc::clone(&control_socket);
            let state = Arc::clone(&self.state);
            let injector = Arc::clone(&self.input_injector);
            let paced_sender_ctrl = Arc::clone(&paced_sender);
            let nack_tx_ctrl = nack_tx;
            let config_fps = self.config.fps;
            let expected_token = self.config.auth_token;
            tokio::spawn(async move {
                let mut keyboard = KeyboardMonitor::default();
                let mut buf = [0u8; 4096];
                while state.is_running.load(Ordering::Relaxed) {
                    let recv_res = tokio::select! {
                        res = socket.recv_from(&mut buf) => res,
                        _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                    };
                    match recv_res {
                        Ok((len, src)) => {
                            let data = &buf[..len];
                            if data.is_empty() {
                                continue;
                            }

                            // 0. Если STUN-ответ ещё не получен, проверяем STUN Binding Response
                            if state.public_endpoint.read().is_none() {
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
                                        if let Ok(input_pkt) = InputPacket::from_packet(data) {
                                            if input_pkt.session_id == active_sid {
                                                *state.last_client_activity.lock() = Instant::now();
                                                let result = injector.inject(&input_pkt.event);
                                                keyboard.record(&input_pkt.event, &result);
                                                if let Err(e) = result {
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

                                match ctrl_msg {
                                    ControlMessage::ClientHello(hello) => {
                                        let handshake_res: Result<
                                            (u64, VideoCodec),
                                            Option<&'static str>,
                                        > = {
                                            let _session_guard =
                                                state.session_lifecycle_lock.lock();
                                            let existing_ctrl =
                                                *state.client_control_endpoint.read();
                                            let last_elapsed =
                                                state.last_client_activity.lock().elapsed();
                                            if let Err(reason) = should_accept_client_hello(
                                                expected_token,
                                                hello.client_token,
                                                existing_ctrl,
                                                src,
                                                last_elapsed,
                                            ) {
                                                Err(Some(reason))
                                            } else {
                                                match generate_nonzero_random_u64() {
                                                    Ok(new_sid) => {
                                                        // Выбираем лучший кодек из поддерживаемых клиентом (учитывая preferred_codec)
                                                        let selected = match hello.preferred_codec {
                                                            Some(pref)
                                                                if hello
                                                                    .supported_codecs
                                                                    .contains(&pref) =>
                                                            {
                                                                pref
                                                            }
                                                            _ if hello
                                                                .supported_codecs
                                                                .contains(&VideoCodec::HEVC) =>
                                                            {
                                                                VideoCodec::HEVC
                                                            }
                                                            _ => VideoCodec::H264,
                                                        };

                                                        let client_video_addr =
                                                            if hello.video_port > 0 {
                                                                SocketAddr::new(
                                                                    src.ip(),
                                                                    hello.video_port,
                                                                )
                                                            } else {
                                                                src
                                                            };

                                                        *state.last_client_activity.lock() =
                                                            Instant::now();
                                                        *state.client_control_endpoint.write() =
                                                            Some(src);
                                                        *state.client_endpoint.write() =
                                                            Some(client_video_addr);
                                                        *state.selected_codec.write() = selected;
                                                        state
                                                            .session_id
                                                            .store(new_sid, Ordering::SeqCst);
                                                        reset_session_congestion(&state);
                                                        // Форсируем первый I-кадр (IDR) для немедленного отображения
                                                        state
                                                            .force_keyframe
                                                            .store(true, Ordering::SeqCst);

                                                        Ok((new_sid, selected))
                                                    }
                                                    Err(err) => {
                                                        tracing::error!(
                                                            "Сбой CSPRNG при генерации session_id для {}: {} — handshake прерван",
                                                            src,
                                                            err
                                                        );
                                                        Err(None)
                                                    }
                                                }
                                            }
                                        };

                                        let (new_sid, selected) = match handshake_res {
                                            Ok(pair) => pair,
                                            Err(Some(reason)) => {
                                                tracing::warn!(
                                                    "Отклонён ClientHello от {}: {}",
                                                    src,
                                                    reason
                                                );
                                                continue;
                                            }
                                            Err(None) => continue,
                                        };

                                        tracing::info!(
                                            "Клиент подключился: {} (v{}) с адреса {} [session_id={}]",
                                            hello.client_name,
                                            hello.client_version,
                                            src,
                                            new_sid
                                        );

                                        // Синхронизируем инжектор ввода с координатами и разрешением активного монитора хоста
                                        let real_w = state.display_width.load(Ordering::Relaxed);
                                        let real_h = state.display_height.load(Ordering::Relaxed);
                                        if real_w > 0 && real_h > 0 {
                                            let mon_idx =
                                                state.target_monitor_index.load(Ordering::Relaxed);
                                            sync_injector_region_blocking(
                                                &injector, mon_idx, real_w, real_h,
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
                                        let negotiated_fps =
                                            negotiate_client_fps(hello.target_fps, config_fps);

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

                                        keyboard = KeyboardMonitor::default();
                                        let response = ControlMessage::ServerHello(ServerHello {
                                            server_name: "remote-ward-host".into(),
                                            server_version: "0.1.0".into(),
                                            protocol_version: PROTOCOL_VERSION as u32,
                                            session_id: new_sid,
                                            selected_codec: selected,
                                            strategy,
                                            width: if real_w > 0 {
                                                real_w
                                            } else {
                                                hello.screen_width
                                            },
                                            height: if real_h > 0 {
                                                real_h
                                            } else {
                                                hello.screen_height
                                            },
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

                                    ControlMessage::Ping {
                                        session_id: ping_sid,
                                        sequence,
                                        send_timestamp_us,
                                    } => {
                                        let pong = ControlMessage::Pong {
                                            session_id: ping_sid,
                                            sequence,
                                            send_timestamp_us,
                                        };
                                        if let Ok(pong_bytes) = pong.to_packet() {
                                            let _ = socket.send_to(&pong_bytes, src).await;
                                        }
                                        if is_authorized_session {
                                            if let Some(summary) =
                                                keyboard.report(ping_sid, Instant::now())
                                            {
                                                if let Ok(bytes) = summary.to_packet() {
                                                    if let Err(e) =
                                                        socket.send_to(&bytes, src).await
                                                    {
                                                        tracing::trace!("Keyboard stats: {e}");
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    ControlMessage::ChangeStreamSettings {
                                        target_bitrate_kbps,
                                        target_fps,
                                        ..
                                    } if is_authorized_session => {
                                        let clamped = target_bitrate_kbps.clamp(4_000, 60_000);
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
                                        ..
                                    } if is_authorized_session => {
                                        // Полноценная динамическая ABR-адаптация через CongestionController (EWMA RTT + AIMD)
                                        let mut cc = state.congestion.write();
                                        let new_bitrate =
                                            cc.update_feedback(rtt_us, packet_loss_rate);
                                        state
                                            .target_bitrate_kbps
                                            .store(new_bitrate, Ordering::SeqCst);

                                        if packet_loss_rate > 0.08 {
                                            state.force_keyframe.store(true, Ordering::SeqCst);
                                        }
                                    }

                                    ControlMessage::SwitchMonitor { monitor_index, .. }
                                        if is_authorized_session =>
                                    {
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
                                    }

                                    ControlMessage::SetLocalCursor { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::info!("Клиент установил локальный аппаратный курсор (0 мс задержки): {}", enabled);
                                        state.local_cursor_enabled.store(enabled, Ordering::SeqCst);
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

        // Фоновый Watchdog активности клиента (Heartbeat / Stuck Keys protection)
        let watchdog_task = {
            let state_wd = Arc::clone(&self.state);
            let injector_wd = Arc::clone(&self.input_injector);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                while state_wd.is_running.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let has_client = {
                        let ctrl = state_wd.client_control_endpoint.read();
                        let video = state_wd.client_endpoint.read();
                        ctrl.is_some() || video.is_some()
                    };
                    if has_client {
                        let last_active = *state_wd.last_client_activity.lock();
                        let timeout = Duration::from_millis(2000);
                        if last_active.elapsed() > timeout {
                            let timed_out_sid = state_wd.session_id.load(Ordering::Acquire);
                            if try_expire_session_atomic(&state_wd, timed_out_sid, timeout) {
                                tracing::warn!(
                                    "Таймаут сессии клиента (>2000 мс без активности, sid={}). Сброс состояния клавиш.",
                                    timed_out_sid
                                );
                                injector_wd.release_all();
                            }
                        }
                    }
                }
            })
        };

        // 3. Запуск конвейера захвата и кодирования кадров
        let bitrate_kbps = self.config.bitrate_kbps;

        // Канал синхронизации первого кадра
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<(u32, u32)>(1);

        // Структура исходящего кадра для развязки захвата экрана и сетевой отправки с пейсингом
        struct OutgoingVideoFrame {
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
        let video_sender_thread = std::thread::Builder::new()
            .name("video-sender".into())
            .spawn(move || {
                let _timer = core_transport::ScopedTimerPeriod::set(1);
                while is_running_sender.load(Ordering::Relaxed) {
                    match sender_rx.blocking_recv() {
                        Some(frame) => {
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

        let encoder_lock: Arc<Mutex<Option<NvencEncoder>>> = Arc::new(Mutex::new(None));
        let capture_paused = Arc::new(AtomicBool::new(false));
        let cache_nvenc_resources = Arc::new(AtomicBool::new(false));
        let tracking_lock = Arc::new(Mutex::new(EncoderTrackingState::new(
            VideoCodec::H264,
            bitrate_kbps,
            self.config.fps,
            Duration::from_secs(2),
        )));
        let encode_buf_lock = Arc::new(Mutex::new(Vec::<u8>::with_capacity(256 * 1024)));
        let packet_pool_rx_lock = Arc::new(Mutex::new(packet_pool_rx));

        let encoder_clone = Arc::clone(&encoder_lock);
        let supervisor_encoder = Arc::clone(&encoder_lock);
        let capture_paused_clone = Arc::clone(&capture_paused);
        let cache_nvenc_resources_clone = Arc::clone(&cache_nvenc_resources);
        let tracking_clone = Arc::clone(&tracking_lock);
        let supervisor_tracking = Arc::clone(&tracking_lock);
        let encode_buf_clone = Arc::clone(&encode_buf_lock);
        let packet_pool_rx_clone = Arc::clone(&packet_pool_rx_lock);
        let sender_tx_capture = sender_tx.clone();
        let stream_start_instant = Instant::now();

        // 4. Запуск фонового захвата системного звука Windows (WASAPI Loopback)
        let state_audio = Arc::clone(&self.state);
        let state_audio_active = Arc::clone(&self.state);
        let video_socket_audio = Arc::clone(&video_socket);
        let mut audio_seq = 0u32;

        let audio_capture = match crate::audio_capture::WasapiAudioCapture::start_with_active_check(
            move || {
                state_audio_active.session_id.load(Ordering::Relaxed) != 0
                    && state_audio_active.client_endpoint.read().is_some()
            },
            move |pcm_data, timestamp_us| {
                if let Some(target_addr) = *state_audio.client_endpoint.read() {
                    let active_sid = state_audio.session_id.load(Ordering::Relaxed);
                    send_audio_pcm_chunked(
                        active_sid,
                        &mut audio_seq,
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

        // 5. Пайплайн захвата экрана (WGC) и кодирования (NVENC)
        let state_capture = Arc::clone(&self.state);
        let injector_frame = Arc::clone(&self.input_injector);
        let on_frame: FrameCallback = Arc::new(move |texture_raw, device_raw, width, height| {
            let mut enc_guard = encoder_clone.lock();
            if capture_paused_clone.load(Ordering::SeqCst) {
                return Ok(());
            }
            let mut tracking = tracking_clone.lock();
            let current_target_bitrate = state_capture.target_bitrate_kbps.load(Ordering::Relaxed);
            let current_target_fps = state_capture.target_fps.load(Ordering::Relaxed);
            let now = Instant::now();

            // Инициализация или переинициализация энкодера при смене разрешения/смене устройства D3D11/первом кадре
            let need_reinit = match enc_guard.as_ref() {
                Some(enc) => enc.dimensions() != (width, height) || enc.device_ptr() != device_raw,
                None => true,
            };

            if need_reinit {
                let codec = *state_capture.selected_codec.read();
                let target_sig = (width, height, device_raw as usize, codec);
                if tracking.init_cooldown.is_cooling_down(now)
                    && tracking.failed_init_target == Some(target_sig)
                {
                    return Ok(());
                }

                tracing::info!(
                    "(Пере)инициализация энкодера GPU для разрешения {}x{}...",
                    width,
                    height
                );
                // Освобождаем старую сессию NVENC до создания новой
                *enc_guard = None;
                let mon_idx = state_capture.target_monitor_index.load(Ordering::Relaxed);
                sync_injector_region(&injector_frame, mon_idx, width, height);
                tracking.last_codec = codec;
                // SAFETY: `device_raw` — валидный указатель на `ID3D11Device`,
                // переданный из активного синхронного колбэка сессии захвата WGC/DXGI.
                match unsafe {
                    NvencEncoder::new_from_raw_device(
                        device_raw,
                        width,
                        height,
                        current_target_fps,
                        current_target_bitrate,
                        codec,
                    )
                } {
                    Ok(enc) => {
                        *enc_guard = Some(enc);
                        tracking.last_bitrate_kbps = current_target_bitrate;
                        tracking.last_fps = current_target_fps;
                        tracking.init_cooldown.reset();
                        tracking.reconfig_cooldown.reset();
                        tracking.failed_init_target = None;
                        state_capture.display_width.store(width, Ordering::Relaxed);
                        state_capture
                            .display_height
                            .store(height, Ordering::Relaxed);
                        let _ = init_tx.try_send((width, height));
                        tracing::info!(
                            "Аппаратный энкодер NVENC успешно привязан: {}x{} @ {} FPS (битрейт: {} кбит/с)",
                            width, height, current_target_fps, current_target_bitrate
                        );
                    }
                    Err(e) => {
                        tracking.init_cooldown.trigger(now);
                        tracking.failed_init_target = Some(target_sig);
                        tracing::error!("Ошибка инициализации NvencEncoder: {:?}", e);
                        return Err(Box::new(std::io::Error::other(format!(
                            "Encoder init failed: {:?}",
                            e
                        ))));
                    }
                }
            }

            // Проверяем, есть ли авторизованная активная сессия (active_sid != 0) и подключённый клиент
            let active_sid = state_capture.session_id.load(Ordering::SeqCst);
            if active_sid == 0 {
                return Ok(());
            }
            let client_addr = *state_capture.client_endpoint.read();
            let target_addr = match client_addr {
                Some(addr) => addr,
                None => return Ok(()), // Холостой режим при отсутствии клиентов
            };

            // Проверяем смену кодека на лету до заимствования `encoder`
            let current_codec = *state_capture.selected_codec.read();
            if current_codec != tracking.last_codec {
                let target_sig = (width, height, device_raw as usize, current_codec);
                if tracking.init_cooldown.is_cooling_down(now)
                    && tracking.failed_init_target == Some(target_sig)
                {
                    return Ok(());
                }

                tracing::info!(
                    "Смена кодека на лету: {:?} -> {:?}",
                    tracking.last_codec,
                    current_codec
                );
                // Освобождаем существующую сессию NVENC до создания новой (лимит сессий/VRAM GeForce)
                *enc_guard = None;
                // SAFETY: `device_raw` — валидный указатель на `ID3D11Device`,
                // переданный из активного синхронного колбэка сессии захвата WGC/DXGI.
                match unsafe {
                    NvencEncoder::new_from_raw_device(
                        device_raw,
                        width,
                        height,
                        current_target_fps,
                        current_target_bitrate,
                        current_codec,
                    )
                } {
                    Ok(new_enc) => {
                        *enc_guard = Some(new_enc);
                        tracking.last_codec = current_codec;
                        tracking.last_bitrate_kbps = current_target_bitrate;
                        tracking.last_fps = current_target_fps;
                        tracking.init_cooldown.reset();
                        tracking.reconfig_cooldown.reset();
                        tracking.failed_init_target = None;
                    }
                    Err(e) => {
                        tracking.init_cooldown.trigger(now);
                        tracking.failed_init_target = Some(target_sig);
                        tracing::error!(
                            "Ошибка переинициализации NVENC на кодек {:?}: {:?}",
                            current_codec,
                            e
                        );
                        return Ok(());
                    }
                }
            }

            let encoder = match enc_guard.as_mut() {
                Some(e) => e,
                None => return Ok(()),
            };

            {
                let fps_changed = current_target_fps != tracking.last_fps;
                let bitrate_dropped =
                    tracking.last_bitrate_kbps >= current_target_bitrate.saturating_add(2_000);
                let bitrate_grew =
                    current_target_bitrate >= tracking.last_bitrate_kbps.saturating_add(3_000);

                if (fps_changed || bitrate_dropped || bitrate_grew)
                    && !tracking.reconfig_cooldown.is_cooling_down(now)
                {
                    // Динамическое изменение битрейта и частоты кадров с гистерезисом (ABR и авто-согласование)
                    if let Err(e) = encoder.reconfigure(current_target_bitrate, current_target_fps)
                    {
                        tracking.reconfig_cooldown.trigger(now);
                        tracing::warn!(
                            "Не удалось динамически перенастроить NVENC ({} кбит/с @ {} FPS): {:?}",
                            current_target_bitrate,
                            current_target_fps,
                            e
                        );
                    } else {
                        tracking.last_bitrate_kbps = current_target_bitrate;
                        tracking.last_fps = current_target_fps;
                        tracking.reconfig_cooldown.reset();
                    }
                }
            }

            // Проверяем заполненность канала отправки ДО вызова NVENC, чтобы не сдвигать
            // бесконечную DPB-цепочку (0xFFFFFFFF) и не тратить `force_keyframe` на кадр, который будет отброшен
            if sender_tx_capture.capacity() == 0 {
                tracing::debug!("Очередь видеопакетов заполнена, пропуск кадра до кодирования");
                return Ok(());
            }

            let force_idr = state_capture.force_keyframe.swap(false, Ordering::SeqCst);
            let frame_id = state_capture.frame_counter.fetch_add(1, Ordering::SeqCst);

            // Монотонная метка времени в микросекундах
            let timestamp_us = stream_start_instant.elapsed().as_micros() as u64;

            let cache_reg = cache_nvenc_resources_clone.load(Ordering::Relaxed);
            let mut encode_buf = encode_buf_clone.lock();
            // Кодирование кадра на GPU в NVENC без аллокаций в переиспользуемый буфер
            // Для WGC swapchain pool кэшируем регистрацию с COM AddRef; для DXGI разрегистрируем до ReleaseFrame()
            // SAFETY: `texture_raw` — валидный `ID3D11Texture2D` текущего кадра, созданный на том же
            // `ID3D11Device`, что и `encoder`, и остающийся живым на всё время синхронного колбэка.
            match unsafe {
                encoder.encode_frame_raw_into_ex(texture_raw, force_idr, cache_reg, &mut encode_buf)
            } {
                Ok((is_kf, _lat_us)) => {
                    let mut packets = packet_pool_rx_clone
                        .lock()
                        .try_recv()
                        .unwrap_or_else(|_| Vec::with_capacity(PREALLOCATED_PACKETS_PER_FRAME));

                    // Фрагментация на UDP-датаграммы MTU 1380 с переиспользованием пула буферов
                    let packet_count = FramePacketizer::packetize_into_pool(
                        active_sid,
                        frame_id as u32,
                        timestamp_us,
                        is_kf,
                        &encode_buf,
                        core_protocol::DEFAULT_MAX_PAYLOAD_SIZE,
                        &mut packets,
                    );

                    if frame_id == 0 || is_kf {
                        tracing::info!(
                            "Отправлен {} #{}: {} байт ({} пакетов) клиенту {}",
                            if is_kf { "KEYFRAME" } else { "кадр" },
                            frame_id,
                            encode_buf.len(),
                            packet_count,
                            target_addr
                        );
                    }

                    // Неблокирующая передача в асинхронный поток отправки — WGC завершается мгновенно (< 1.5 мс)
                    let outgoing = OutgoingVideoFrame {
                        frame_id: frame_id as u32,
                        packet_count,
                        packets,
                        target_addr,
                    };
                    if let Err(err) = sender_tx_capture.try_send(outgoing) {
                        if let tokio::sync::mpsc::error::TrySendError::Full(dropped) = err {
                            let _ = packet_pool_tx_capture.try_send(dropped.packets);
                            state_capture.force_keyframe.store(true, Ordering::SeqCst);
                        }
                        tracing::debug!(
                            "Очередь видеопакетов заполнена, пропуск кадра #{}",
                            frame_id
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!("Ошибка кодирования кадра #{}: {:?}", frame_id, e);
                    // Сбрасываем энкодер для немедленной переинициализации на новом устройстве при сбросе GPU драйвера (TDR / Device Removed)
                    *enc_guard = None;
                }
            }

            Ok(())
        });

        // Запуск начальной сессии захвата (WGC с автоматическим отказоустойчивым переключением на DXGI)
        let initial_monitor = self.state.target_monitor_index.load(Ordering::Relaxed);
        let initial_cursor = self.state.local_cursor_enabled.load(Ordering::Relaxed);

        cache_nvenc_resources.store(false, Ordering::SeqCst);
        let mut capture_session: Option<ScreenCaptureSession> = match start_capture_blocking(
            initial_monitor,
            !initial_cursor,
            false,
            Arc::clone(&on_frame),
        )
        .await
        {
            Ok(sess) => Some(sess),
            Err(e) => {
                self.state.is_running.store(false, Ordering::SeqCst);
                self.input_injector.release_all();
                cache_nvenc_resources.store(false, Ordering::SeqCst);
                capture_paused.store(true, Ordering::SeqCst);
                *supervisor_encoder.lock() = None;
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
        cache_nvenc_resources.store(init_backend == CaptureBackend::Wgc, Ordering::SeqCst);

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

        if let Ok((w, h)) = init_rx.try_recv() {
            tracing::info!("Пайплайн WGC -> NVENC активен ({}x{})", w, h);
        }

        // Цикл наблюдения за переключением мониторов, закрытием WGC и восстановлением захвата
        let mut current_monitor = initial_monitor;
        let mut current_cursor = initial_cursor;
        let mut capture_dead = false;
        let mut next_capture_retry = Instant::now();
        let mut last_capture_started_at = Instant::now();
        let supervisor_state = Arc::clone(&self.state);
        let supervisor_injector = Arc::clone(&self.input_injector);
        let control_socket_ack = Arc::clone(&control_socket);

        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Получен сигнал завершения (Ctrl+C). Остановка сервера...");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if !supervisor_state.is_running.load(Ordering::Relaxed) {
                        break;
                    }

                    // 1. Обработка неожиданного закрытия WGC (on_closed) с автоперезапуском / failover на DXGI
                    if capture_session.as_ref().is_some_and(ScreenCaptureSession::is_closed) {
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

                        cache_nvenc_resources.store(false, Ordering::SeqCst);
                        capture_paused.store(true, Ordering::SeqCst);
                        *supervisor_encoder.lock() = None;
                        supervisor_tracking.lock().reset_cooldowns();
                        stop_capture_blocking(capture_session.take()).await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        capture_paused.store(false, Ordering::SeqCst);

                        match start_capture_blocking(
                            current_monitor,
                            !current_cursor,
                            force_dxgi,
                            Arc::clone(&on_frame),
                        )
                        .await
                        {
                            Ok(restarted) => {
                                cache_nvenc_resources.store(
                                    restarted.backend == CaptureBackend::Wgc,
                                    Ordering::SeqCst,
                                );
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
                                supervisor_state.force_keyframe.store(true, Ordering::SeqCst);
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
                    let target_monitor = supervisor_state.target_monitor_index.load(Ordering::Relaxed);
                    let target_cursor = supervisor_state.local_cursor_enabled.load(Ordering::Relaxed);

                    if target_monitor != current_monitor || target_cursor != current_cursor {
                        tracing::info!(
                            "Динамическое переключение источника захвата: монитор #{} -> #{}, аппаратный курсор клиента: {} -> {}",
                            current_monitor, target_monitor, current_cursor, target_cursor
                        );
                        // Сначала приостанавливаем обработку кадров и сбрасываем NVENC, пока D3D11 устройство и
                        // текстуры активной сессии захвата ещё живы (иначе nvEncUnregisterResource попадёт на освобождённые ресурсы)
                        cache_nvenc_resources.store(false, Ordering::SeqCst);
                        capture_paused.store(true, Ordering::SeqCst);
                        *supervisor_encoder.lock() = None;
                        supervisor_tracking.lock().reset_cooldowns();
                        stop_capture_blocking(capture_session.take()).await;

                        // Даем 50 мс для полного завершения потока WGC и освобождения ресурсов GPU
                        tokio::time::sleep(Duration::from_millis(50)).await;

                        // Проверяем актуальный целевой монитор после паузы (на случай серии нажатий)
                        let target_monitor = supervisor_state.target_monitor_index.load(Ordering::Relaxed);
                        let target_cursor = supervisor_state.local_cursor_enabled.load(Ordering::Relaxed);

                        capture_paused.store(false, Ordering::SeqCst);
                        match start_capture_blocking(
                            target_monitor,
                            !target_cursor,
                            false,
                            Arc::clone(&on_frame),
                        )
                        .await
                        {
                            Ok(new_session) => {
                                cache_nvenc_resources.store(
                                    new_session.backend == CaptureBackend::Wgc,
                                    Ordering::SeqCst,
                                );
                                supervisor_state.display_width.store(new_session.width, Ordering::Relaxed);
                                supervisor_state.display_height.store(new_session.height, Ordering::Relaxed);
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
                                supervisor_state.force_keyframe.store(true, Ordering::SeqCst);
                                tracing::info!(
                                    "Захват успешно переключен на монитор #{} [{:?}]: {}x{}",
                                    target_monitor, new_session.backend, new_session.width, new_session.height
                                );

                                // Отправляем подтверждение клиенту о новом мониторе и его разрешении на control endpoint
                                let client_target = *supervisor_state.client_control_endpoint.read();
                                if let Some(target_addr) = client_target {
                                    let active_sid = supervisor_state.session_id.load(Ordering::Relaxed);
                                    let ack = ControlMessage::SwitchMonitorAck {
                                        session_id: active_sid,
                                        monitor_index: target_monitor,
                                        width: new_session.width,
                                        height: new_session.height,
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
                                    target_monitor, e, current_monitor
                                );
                                supervisor_state.target_monitor_index.store(current_monitor, Ordering::Relaxed);
                                match start_capture_blocking(
                                    current_monitor,
                                    !current_cursor,
                                    false,
                                    Arc::clone(&on_frame),
                                )
                                .await
                                {
                                    Ok(fallback_session) => {
                                        cache_nvenc_resources.store(
                                            fallback_session.backend == CaptureBackend::Wgc,
                                            Ordering::SeqCst,
                                        );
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
                                        next_capture_retry =
                                            Instant::now() + Duration::from_secs(1);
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
                            Arc::clone(&on_frame),
                        )
                        .await
                        {
                            Ok(recovered) => {
                                cache_nvenc_resources.store(
                                    recovered.backend == CaptureBackend::Wgc,
                                    Ordering::SeqCst,
                                );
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
                                supervisor_state.force_keyframe.store(true, Ordering::SeqCst);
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
            }
        }

        self.state.is_running.store(false, Ordering::SeqCst);
        self.input_injector.release_all();
        // Явный порядок остановки: сначала запрещаем создание новых сессий NVENC и уничтожаем
        // текущий NvencEncoder ДО остановки capture_session (чтобы не зависеть от обратного порядка Drop).
        cache_nvenc_resources.store(false, Ordering::SeqCst);
        capture_paused.store(true, Ordering::SeqCst);
        *supervisor_encoder.lock() = None;
        stop_capture_blocking(capture_session.take()).await;
        // Освобождаем последний отправитель video-sender канала (on_frame + sender_tx) до join.
        drop(on_frame);
        drop(sender_tx);
        shutdown_tasks_and_threads(
            [stun_task, discovery_task, control_task, watchdog_task],
            audio_capture,
            [hole_punch_thread, video_sender_thread, nack_thread],
        )
        .await;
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

/// Извлекает ненулевое поле `"auth_token"` (число `u64` или строку) из JSON-конфига без внешних зависимостей.
fn parse_auth_token_from_json(content: &str) -> Option<u64> {
    let bytes = content.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i + 1;
            i += 1;
            let mut escaped = false;
            while i < bytes.len() {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let key = &content[start..i];
            i += 1;

            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            if i < bytes.len() && bytes[i] == b':' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }

                if key == "auth_token" && i < bytes.len() {
                    if bytes[i] == b'"' {
                        let val_start = i + 1;
                        i += 1;
                        let mut val_escaped = false;
                        while i < bytes.len() {
                            if val_escaped {
                                val_escaped = false;
                            } else if bytes[i] == b'\\' {
                                val_escaped = true;
                            } else if bytes[i] == b'"' {
                                break;
                            }
                            i += 1;
                        }
                        if i < bytes.len() {
                            return HostConfig::parse_auth_token_str(&content[val_start..i]);
                        }
                        return None;
                    } else {
                        let val_start = i;
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        if i > val_start {
                            if let Ok(v) = content[val_start..i].parse::<u64>() {
                                return (v != 0).then_some(v);
                            }
                        }
                        return None;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Строгая проверка точного совпадения `SocketAddr` (IP + порт).
#[inline]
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

/// Максимальный размер PCM-фрагмента аудио в одной UDP-датаграмме:
/// 1360 байт кратно 4 (16-bit stereo), укладывается в MTU 1380 и клиентский буфер 2048 B (`WSAEMSGSIZE`).
const MAX_AUDIO_CHUNK_BYTES: usize = 1360;

/// Кодирует и отправляет захваченный WASAPI PCM-буфер порциями `<= MAX_AUDIO_CHUNK_BYTES` без аллокаций в куче.
fn send_audio_pcm_chunked<F>(
    session_id: u64,
    audio_seq: &mut u32,
    timestamp_us: u64,
    pcm_data: &[u8],
    mut send_datagram: F,
) where
    F: FnMut(&[u8]),
{
    let aligned_len = pcm_data.len() & !3;
    if session_id == 0 || aligned_len == 0 {
        return;
    }

    let aligned_pcm = &pcm_data[..aligned_len];
    let hdr_len = core_protocol::DatagramHeader::SIZE;
    let mut packet_buf = [0u8; core_protocol::DatagramHeader::SIZE + MAX_AUDIO_CHUNK_BYTES];

    for chunk in aligned_pcm.chunks(MAX_AUDIO_CHUNK_BYTES) {
        *audio_seq = audio_seq.wrapping_add(1);
        let total_len = hdr_len + chunk.len();
        let header = core_protocol::DatagramHeader::new(
            session_id,
            core_protocol::ChannelId::AudioHostToClient,
            0,
            *audio_seq,
            0,
            1,
            timestamp_us,
            chunk.len() as u16,
        );
        packet_buf[..hdr_len].copy_from_slice(header.as_bytes());
        packet_buf[hdr_len..total_len].copy_from_slice(chunk);
        send_datagram(&packet_buf[..total_len]);
    }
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
    reset_session_congestion(state);
    true
}

#[inline]
fn clamp_target_fps(fps: u32) -> u32 {
    fps.clamp(30, 144)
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
    let initial_bitrate = state.initial_bitrate_kbps;
    let cc_config = CongestionConfig {
        initial_bitrate_kbps: initial_bitrate,
        ..Default::default()
    };
    *state.congestion.write() = CongestionController::new(cc_config);
    state
        .target_bitrate_kbps
        .store(initial_bitrate, Ordering::SeqCst);
}

async fn start_capture_blocking(
    monitor_index: u32,
    with_cursor: bool,
    force_dxgi: bool,
    on_frame: FrameCallback,
) -> Result<ScreenCaptureSession, host_capture::CaptureError> {
    tokio::task::spawn_blocking(move || {
        if force_dxgi {
            ScreenCaptureSession::start_dxgi_monitor(
                monitor_index as usize,
                move |tex, dev, w, h| on_frame(tex, dev, w, h),
            )
        } else {
            ScreenCaptureSession::start_monitor(
                monitor_index as usize,
                with_cursor,
                move |tex, dev, w, h| on_frame(tex, dev, w, h),
            )
        }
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

/// Счётчик временного отката (cooldown) для предотвращения повторения сбоев NVENC на 60-144 FPS.
struct RetryCooldown {
    retry_after: Option<Instant>,
    backoff: Duration,
}

impl RetryCooldown {
    fn new(backoff: Duration) -> Self {
        Self {
            retry_after: None,
            backoff,
        }
    }

    fn is_cooling_down(&self, now: Instant) -> bool {
        self.retry_after.is_some_and(|until| now < until)
    }

    fn trigger(&mut self, now: Instant) {
        self.retry_after = Some(now + self.backoff);
    }

    fn reset(&mut self) {
        self.retry_after = None;
    }
}

/// Отслеживание активных параметров NVENC и cooldown-таймеров переинициализации/перенастройки.
struct EncoderTrackingState {
    last_codec: VideoCodec,
    last_bitrate_kbps: u32,
    last_fps: u32,
    init_cooldown: RetryCooldown,
    reconfig_cooldown: RetryCooldown,
    failed_init_target: Option<(u32, u32, usize, VideoCodec)>,
}

impl EncoderTrackingState {
    fn new(
        initial_codec: VideoCodec,
        initial_bitrate_kbps: u32,
        initial_fps: u32,
        backoff: Duration,
    ) -> Self {
        Self {
            last_codec: initial_codec,
            last_bitrate_kbps: initial_bitrate_kbps,
            last_fps: initial_fps,
            init_cooldown: RetryCooldown::new(backoff),
            reconfig_cooldown: RetryCooldown::new(backoff),
            failed_init_target: None,
        }
    }

    fn reset_cooldowns(&mut self) {
        self.init_cooldown.reset();
        self.reconfig_cooldown.reset();
        self.failed_init_target = None;
    }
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
    fn keyboard_summary_tracks_only_keyboard_results_and_limits_reports() {
        let mut monitor = KeyboardMonitor::default();
        let key = InputEvent::keyboard(0x38, true, false);
        monitor.record(&InputEvent::MouseMoveRelative { dx: 1, dy: 2 }, &Ok(()));
        monitor.record(&key, &Ok(()));
        monitor.record(
            &key,
            &Err(host_input::InputError::InvalidParameters("invalid".into())),
        );
        monitor.record(
            &key,
            &Err(host_input::InputError::SendInputFailed {
                sent: 0,
                expected: 1,
                error_code: 5,
            }),
        );
        let now = Instant::now();
        let expected = KeyboardStats {
            received: 3,
            injected: 1,
            failed: 1,
            rejected: 1,
            last_error: 5,
        };
        assert!(
            matches!(monitor.report(10,now),Some(ControlMessage::KeyboardStats{session_id:10,stats}) if stats==expected)
        );
        assert!(monitor.report(10, now).is_none());
        assert!(monitor.report(10, now + Duration::from_secs(1)).is_some());
    }

    #[test]
    fn test_wgc_nvenc_pipeline() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::Duration;

        let encoded_count = Arc::new(AtomicU32::new(0));
        let ec = Arc::clone(&encoded_count);

        let encoder_opt = Arc::new(std::sync::Mutex::new(None));
        let enc_clone = Arc::clone(&encoder_opt);

        let session = ScreenCaptureSession::start(move |tex, dev, w, h| {
            let mut enc_guard = enc_clone.lock().unwrap();
            if enc_guard.is_none() {
                println!("Init Nvenc with dev={:?}, {}x{}", dev, w, h);
                // SAFETY: `dev` передан из активного синхронного колбэка сессии захвата.
                match unsafe {
                    NvencEncoder::new_from_raw_device(dev, w, h, 60, 20_000, VideoCodec::H264)
                } {
                    Ok(e) => {
                        println!("Nvenc created successfully!");
                        *enc_guard = Some(e);
                    }
                    Err(err) => {
                        println!("Nvenc creation failed: {:?}", err);
                        return Err(Box::new(std::io::Error::other(format!("{:?}", err))));
                    }
                }
            }

            if let Some(ref mut encoder) = *enc_guard {
                // SAFETY: `tex` валиден в пределах синхронного колбэка и создан на устройстве `dev`.
                match unsafe { encoder.encode_frame_raw(tex, false) } {
                    Ok(frame) => {
                        println!(
                            "Frame encoded: len={}, keyframe={}",
                            frame.data.len(),
                            frame.is_keyframe
                        );
                        ec.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(err) => {
                        println!("Frame encode failed: {:?}", err);
                    }
                }
            }
            Ok(())
        });

        match session {
            Ok(mut s) => {
                std::thread::sleep(Duration::from_millis(1500));
                let count = encoded_count.load(Ordering::SeqCst);
                println!("Frames successfully encoded by NVENC in 1.5s: {}", count);
                *encoder_opt.lock().unwrap() = None;
                s.stop();
            }
            Err(e) => {
                println!("Capture session start failed: {:?}", e);
            }
        }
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
    fn test_audio_pcm_chunking_limits_and_alignment() {
        // 4096 байт PCM (1024 стереосэмпла) должны разбиться на фрагменты <= 1360 байт (кратные 4)
        let pcm: Vec<u8> = (0..4096u32).map(|i| (i & 0xFF) as u8).collect();
        let mut seq = 0u32;
        let mut packets: Vec<Vec<u8>> = Vec::new();

        send_audio_pcm_chunked(0x1234_5678, &mut seq, 999_000, &pcm, |dgram| {
            packets.push(dgram.to_vec());
        });

        assert_eq!(packets.len(), 4); // 1360 + 1360 + 1360 + 16 = 4096
        assert_eq!(seq, 4);

        let mut reassembled = Vec::new();
        for (idx, pkt) in packets.iter().enumerate() {
            assert!(
                pkt.len() <= core_protocol::DatagramHeader::SIZE + MAX_AUDIO_CHUNK_BYTES,
                "Аудиопакет #{} превышает лимит 1400 байт: {}",
                idx,
                pkt.len()
            );
            let (hdr, payload) =
                core_protocol::DatagramHeader::parse(pkt).expect("valid audio datagram");
            assert_eq!(hdr.get_session_id(), 0x1234_5678);
            assert_eq!(
                hdr.get_channel().unwrap(),
                core_protocol::ChannelId::AudioHostToClient
            );
            assert!(payload.len() <= 1360);
            assert_eq!(payload.len() % 4, 0);
            reassembled.extend_from_slice(payload);
        }
        assert_eq!(reassembled, pcm);

        // Нулевая сессия или хвост < 4 байт не должны отправляться
        let mut zero_calls = 0usize;
        send_audio_pcm_chunked(0, &mut seq, 1, &pcm, |_| zero_calls += 1);
        send_audio_pcm_chunked(1, &mut seq, 1, &[1, 2, 3], |_| zero_calls += 1);
        assert_eq!(zero_calls, 0);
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
    fn test_retry_cooldown_backoff() {
        let mut cd = RetryCooldown::new(Duration::from_secs(2));
        let t0 = Instant::now();
        assert!(!cd.is_cooling_down(t0));

        cd.trigger(t0);
        assert!(cd.is_cooling_down(t0));
        assert!(cd.is_cooling_down(t0 + Duration::from_millis(1999)));
        assert!(!cd.is_cooling_down(t0 + Duration::from_secs(2)));

        cd.reset();
        assert!(!cd.is_cooling_down(t0));
    }

    #[test]
    fn test_negotiate_client_fps_and_clamp() {
        assert_eq!(negotiate_client_fps(144, 60), 144);
        assert_eq!(negotiate_client_fps(240, 60), 144);
        assert_eq!(negotiate_client_fps(120, 60), 120);
        assert_eq!(negotiate_client_fps(90, 60), 90);
        assert_eq!(negotiate_client_fps(15, 60), 30);
        assert_eq!(negotiate_client_fps(0, 60), 60);
        assert_eq!(negotiate_client_fps(0, 10), 30);
        assert_eq!(clamp_target_fps(144), 144);
        assert_eq!(clamp_target_fps(10), 30);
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

        reset_session_congestion(&state);

        assert_eq!(state.target_bitrate_kbps.load(Ordering::SeqCst), 35_000);
        let cc = state.congestion.read();
        assert_eq!(cc.current_bitrate_kbps(), 35_000);
        assert_eq!(cc.min_rtt_us(), None);
    }
}
