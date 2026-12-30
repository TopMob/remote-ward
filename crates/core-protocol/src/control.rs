use crate::frame::VideoCodec;
use bincode::Options;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamSize {
    #[default]
    Native,
    P540,
    P720,
}

impl StreamSize {
    /// Fit the whole desktop inside an orientation-aware box without upscaling.
    pub fn fit(self, (w, h): (u32, u32)) -> (u32, u32) {
        let (long, short) = match self {
            Self::Native => return (w, h),
            Self::P540 => (960u32, 540u32),
            Self::P720 => (1280, 720),
        };
        let (mw, mh) = if w >= h { (long, short) } else { (short, long) };
        if w <= mw && h <= mh {
            return (w, h);
        }
        let even = |value: u32, bound: u32, divisor: u32| {
            let rounded = (u64::from(value) * u64::from(bound) + u64::from(divisor))
                / (2 * u64::from(divisor));
            (rounded as u32 * 2).max(2)
        };
        if u64::from(w) * u64::from(mh) >= u64::from(h) * u64::from(mw) {
            (mw, even(h, mw, w))
        } else {
            (even(w, mh, h), mh)
        }
    }
}

/// Максимально допустимый размер полезной нагрузки управляющего пакета для защиты от OOM
pub const MAX_CONTROL_PACKET_SIZE: u64 = 4096;
/// Maximum number of missing fragment indices allowed in a single NACK message.
pub const MAX_NACK_INDICES: usize = 32;
pub const MAX_CLIPBOARD_WIRE_BYTES: u32 = 20 * 1024 * 1024;
pub const MAX_CLIPBOARD_TEXT_BYTES: u32 = 1024 * 1024;
pub const MAX_CLIPBOARD_FILES_BYTES: u32 = 100 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_BYTES: u32 = 128 * 1024 * 1024;
pub const CAP_FILES: u32 = crate::transfer::FILES;
pub const CAP_CURSOR: u32 = 1 << 1;
pub const MAX_CURSOR_DIM: u16 = 128;
pub const MAX_CURSOR_COMPRESSED_BYTES: usize = 3584;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyframeReason {
    Startup,
    PacketLoss,
    DecoderReset,
    StreamChange,
    UserRequest,
}

impl std::fmt::Display for KeyframeReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Startup => write!(f, "Startup"),
            Self::PacketLoss => write!(f, "PacketLoss"),
            Self::DecoderReset => write!(f, "DecoderReset"),
            Self::StreamChange => write!(f, "StreamChange"),
            Self::UserRequest => write!(f, "UserRequest"),
        }
    }
}

impl From<&str> for KeyframeReason {
    fn from(s: &str) -> Self {
        if s.eq_ignore_ascii_case("startup") {
            Self::Startup
        } else if s.eq_ignore_ascii_case("decoderreset")
            || s.eq_ignore_ascii_case("decoder reset")
            || s.eq_ignore_ascii_case("decoder queue overflow")
        {
            Self::DecoderReset
        } else if s.eq_ignore_ascii_case("streamchange") || s.eq_ignore_ascii_case("stream change")
        {
            Self::StreamChange
        } else if s.eq_ignore_ascii_case("user")
            || s.eq_ignore_ascii_case("userrequest")
            || s.eq_ignore_ascii_case("user request")
        {
            Self::UserRequest
        } else {
            Self::PacketLoss
        }
    }
}

impl From<String> for KeyframeReason {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamingStrategy {
    /// Локальная сеть Ethernet / сверхбыстрый Wi-Fi 5-6GHz (RTT < 3 мс, 90-120 FPS, битрейт до 45 Мбит/с, FastSync)
    UltraLan,
    /// Стандартный домашний Wi-Fi (RTT 3-15 мс, 60 FPS, WMM QoS, сбалансированный NACK)
    #[default]
    StandardWifi,
    /// Удаленное подключение через интернет / WAN (RTT > 15 мс, консервативный битрейт)
    WanRemote,
}

mod debug;

/// Client handshake payload. Fields are encoded positionally by bincode 1.3; do not reorder.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClientHello {
    pub client_name: String,
    pub client_version: String,
    pub protocol_version: u32,
    pub client_token: u64,
    pub supported_codecs: Vec<VideoCodec>,
    pub preferred_codec: Option<VideoCodec>,
    pub screen_width: u32,
    pub screen_height: u32,
    pub target_fps: u32,
    pub display_refresh_rate: u32,
    pub supports_tearing: bool,
    pub dpi_scale: f32,
    pub video_port: u16,
    /// Клиент поддерживает NACK (Selective Retransmit)
    pub supports_nack: bool,
}

impl Default for ClientHello {
    fn default() -> Self {
        Self {
            client_name: "remote-ward-client".into(),
            client_version: "0.1.0".into(),
            protocol_version: crate::packet::PROTOCOL_VERSION as u32,
            client_token: 0,
            supported_codecs: vec![VideoCodec::H264],
            preferred_codec: Some(VideoCodec::H264),
            screen_width: 1920,
            screen_height: 1080,
            target_fps: 60,
            display_refresh_rate: 60,
            supports_tearing: true,
            dpi_scale: 1.0,
            video_port: default_video_port(),
            supports_nack: true,
        }
    }
}

/// Server handshake payload. Fields are encoded positionally by bincode 1.3; do not reorder.
///
/// `video_port` is omitted from direct `bincode::serialize(&server_hello)` calls and is carried
/// instead as an optional 4-byte `b"VP" + u16_be` trailer by `ControlMessage::to_bytes` /
/// `ControlMessage::from_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHello {
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: u32,
    pub session_id: u64,
    pub selected_codec: VideoCodec,
    pub strategy: StreamingStrategy,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    /// Сервер включил NACK
    pub nack_enabled: bool,
    /// Excluded from the bincode body so default-port packets remain wire-compatible.
    /// Direct bincode serialization drops this field; use `ControlMessage::to_bytes` / `from_bytes`.
    #[serde(skip, default = "default_video_port")]
    pub video_port: u16,
}

pub const fn default_video_port() -> u16 {
    48000
}

impl Default for ServerHello {
    fn default() -> Self {
        Self {
            server_name: "remote-ward-host".into(),
            server_version: "0.1.0".into(),
            protocol_version: crate::packet::PROTOCOL_VERSION as u32,
            session_id: 0,
            selected_codec: VideoCodec::H264,
            strategy: StreamingStrategy::StandardWifi,
            width: 1920,
            height: 1080,
            target_fps: 60,
            nack_enabled: true,
            video_port: default_video_port(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ClipboardPacket {
    Hello {
        files: bool,
        revision: u64,
    },
    Data {
        meta: ClipboardMeta,
        index: u32,
        bytes: Vec<u8>,
    },
    Ack {
        id: u64,
        next: u32,
        mask: u64,
    },
    Done {
        id: u64,
        accepted: bool,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardKind {
    Text,
    Dib,
    DibV5,
    Files,
}

impl ClipboardKind {
    pub const fn max_raw_bytes(self) -> u32 {
        match self {
            Self::Text => MAX_CLIPBOARD_TEXT_BYTES,
            Self::Files => MAX_CLIPBOARD_FILES_BYTES,
            Self::Dib | Self::DibV5 => MAX_CLIPBOARD_IMAGE_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardMeta {
    pub id: u64,
    pub base: u64,
    pub kind: ClipboardKind,
    pub raw: u32,
    pub size: u32,
    pub crc: u32,
}

impl ClipboardMeta {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.id == 0 {
            return Err("clipboard id must be non-zero");
        }
        if self.size == 0 || self.size > self.raw {
            return Err("invalid clipboard compressed size");
        }
        if self.size > MAX_CLIPBOARD_WIRE_BYTES {
            return Err("clipboard wire size exceeds limit");
        }
        if self.raw > self.kind.max_raw_bytes() {
            return Err("clipboard raw size exceeds limit");
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ControlMessage {
    ClientHello(ClientHello),
    ServerHello(ServerHello),

    /// Запрос IDR / I-кадра (при потере пакетов или рассинхроне)
    RequestKeyframe {
        session_id: u64,
        reason: KeyframeReason,
    },

    /// NACK: запрос повторной отправки конкретного пакета в кадре.
    /// Используется вместо RequestKeyframe при наличии NACK-поддержки.
    /// Отправляется клиентом, когда обнаружен пропуск пакета в кадре
    /// (timeout ~6ms — меньше одного интервала кадра при 60fps).
    Nack {
        session_id: u64,
        frame_id: u32,
        /// Список индексов пропущенных пакетов (до 32 за раз)
        missing_packet_indices: Vec<u16>,
    },

    /// Изменение настроек на лету (битрейт, fps)
    ChangeStreamSettings {
        session_id: u64,
        target_bitrate_kbps: u32,
        target_fps: u32,
    },

    /// Телеметрия клиента
    ClientStats {
        session_id: u64,
        rtt_us: u32,
        jitter_us: u32,
        decode_latency_us: u32,
        render_latency_us: u32,
        packet_loss_rate: f32,
        /// v2: число восстановленных фрагментов за окно, несмотря на старое имя поля.
        nack_sent_count: u32,
    },

    /// Завершение сессии
    Disconnect {
        session_id: u64,
        reason: String,
    },

    /// Пинг для измерения RTT и джиттера
    Ping {
        session_id: u64,
        sequence: u32,
        send_timestamp_us: u64,
    },

    /// Ответ на пинг
    Pong {
        session_id: u64,
        sequence: u32,
        send_timestamp_us: u64,
    },

    /// Переключение активного монитора на хосте
    SwitchMonitor {
        session_id: u64,
        monitor_index: u32,
    },

    /// Подтверждение переключения монитора с новыми размерами
    SwitchMonitorAck {
        session_id: u64,
        monitor_index: u32,
        width: u32,
        height: u32,
    },

    /// Включение/выключение локального аппаратного курсора на клиенте
    SetLocalCursor {
        session_id: u64,
        enabled: bool,
    },
    Clipboard {
        session_id: u64,
        serial: u64,
        ack: u64,
        text: Option<String>,
    },
    // Append only: bincode uses the variant index on the wire.
    ClientHelloWithRate {
        hello: ClientHello,
        video_kbps: u32,
    },
    ClientHelloWithSize {
        hello: ClientHello,
        video_kbps: u32,
        size: StreamSize,
    },
    /// Запрос включения/выключения приватного виртуального дисплея (с отключением физических мониторов)
    SetPrivacyDisplay {
        session_id: u64,
        enabled: bool,
        width: u32,
        height: u32,
        refresh_rate: u32,
    },
    /// Подтверждение переключения приватного виртуального дисплея
    PrivacyDisplayAck {
        session_id: u64,
        enabled: bool,
        width: u32,
        height: u32,
        error: Option<String>,
    },
    /// Запрос включения/выключения передачи микрофона клиента на виртуальный аудиовход хоста
    SetMicEnabled {
        session_id: u64,
        generation: u64,
        enabled: bool,
    },
    /// Подтверждение состояния виртуального аудиовхода (микрофона) на хосте
    MicStatusAck {
        session_id: u64,
        generation: u64,
        enabled: bool,
        error: Option<String>,
    },
    /// Включение/выключение отправки системного звука с хоста клиенту
    SetHostAudioEnabled {
        session_id: u64,
        enabled: bool,
    },
    BandwidthTest {
        step: u8,
    },
    // Append extensions to preserve all previous bincode discriminants.
    StreamProbe {
        session_id: u64,
        sequence: u64,
        limit: Option<StreamSize>,
    },
    StreamReport {
        session_id: u64,
        sequence: u64,
        width: u32,
        height: u32,
        capture_us: u32,
        encode_us: u32,
        mic_ready: Option<bool>,
        mic_generation: u64,
    },
    HostAudioAck {
        session_id: u64,
        enabled: bool,
    },
    ClipboardSync {
        session_id: u64,
        packet: ClipboardPacket,
    },
    HudProbe {
        session_id: u64,
        screens: bool,
    },
    HudReport {
        session_id: u64,
        monitors: Option<Vec<(u32, u32)>>,
        selected: u32,
        privacy: bool,
        restore_failed: bool,
        video_kbps: u32,
        fps: u32,
        cable: Option<String>,
    },
    Capabilities {
        session_id: u64,
        bits: u32,
        reply: bool,
    },
    Transfer {
        session_id: u64,
        id: u64,
        packet: crate::transfer::Packet,
    },
    CursorShape {
        session_id: u64,
        shape_id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba_zstd: Vec<u8>,
    },
    CursorState {
        session_id: u64,
        shape_id: u64,
        x: i32,
        y: i32,
        visible: bool,
    },
}

fn validate_cursor_shape(
    session_id: u64,
    shape_id: u64,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba_zstd: &[u8],
) -> Result<(), &'static str> {
    if session_id == 0 {
        return Err("cursor shape session_id must be non-zero");
    }
    if shape_id == 0 {
        return Err("cursor shape_id must be non-zero");
    }
    if !(1..=MAX_CURSOR_DIM).contains(&width) || !(1..=MAX_CURSOR_DIM).contains(&height) {
        return Err("cursor shape dimensions out of range");
    }
    if hotspot_x >= width || hotspot_y >= height {
        return Err("cursor hotspot out of bounds");
    }
    if rgba_zstd.is_empty() || rgba_zstd.len() > MAX_CURSOR_COMPRESSED_BYTES {
        return Err("cursor compressed payload size out of range");
    }
    Ok(())
}

fn validate_cursor_state(session_id: u64, shape_id: u64) -> Result<(), &'static str> {
    if session_id == 0 {
        return Err("cursor state session_id must be non-zero");
    }
    if shape_id == 0 {
        return Err("cursor state shape_id must be non-zero");
    }
    Ok(())
}

fn validate_client_hello(hello: &ClientHello) -> Result<(), &'static str> {
    if !hello.dpi_scale.is_finite() || hello.dpi_scale <= 0.0 {
        return Err("invalid client dpi_scale");
    }
    if !(crate::MIN_FPS..=crate::MAX_FPS).contains(&hello.target_fps) {
        return Err("client target_fps out of range");
    }
    if hello.screen_width == 0 || hello.screen_height == 0 {
        return Err("client screen dimensions must be non-zero");
    }
    if hello.supported_codecs.is_empty() {
        return Err("client must offer at least one codec");
    }
    Ok(())
}

impl ControlMessage {
    pub fn stream_request(hello: ClientHello, video_kbps: u32, size: StreamSize) -> Self {
        if size != StreamSize::Native {
            Self::ClientHelloWithSize {
                hello,
                video_kbps,
                size,
            }
        } else {
            Self::ClientHelloWithRate { hello, video_kbps }
        }
    }

    /// Semantic validation separate from wire decoding so callers choose strict rejection or clamping.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::ClientHello(hello) => validate_client_hello(hello),
            Self::ClientHelloWithRate { hello, video_kbps }
            | Self::ClientHelloWithSize {
                hello, video_kbps, ..
            } => {
                validate_client_hello(hello)?;
                if !(crate::MIN_VIDEO_KBPS..=crate::MAX_VIDEO_KBPS).contains(video_kbps) {
                    return Err("video bitrate out of range");
                }
                Ok(())
            }
            Self::ServerHello(hello) => {
                if hello.video_port == 0 {
                    return Err("server video_port must be non-zero");
                }
                if !crate::valid_stream_size(hello.width, hello.height) {
                    return Err("invalid server stream dimensions");
                }
                if !(crate::MIN_FPS..=crate::MAX_FPS).contains(&hello.target_fps) {
                    return Err("server target_fps out of range");
                }
                Ok(())
            }
            Self::Nack {
                missing_packet_indices,
                ..
            } => {
                if missing_packet_indices.is_empty()
                    || missing_packet_indices.len() > MAX_NACK_INDICES
                {
                    return Err("invalid NACK index count");
                }
                let mut sorted = [0u16; MAX_NACK_INDICES];
                for (&idx, slot) in missing_packet_indices.iter().zip(&mut sorted) {
                    if idx as usize >= crate::MAX_PACKETS_PER_FRAME {
                        return Err("NACK packet index out of range");
                    }
                    *slot = idx;
                }
                let slice = &mut sorted[..missing_packet_indices.len()];
                slice.sort_unstable();
                if slice.windows(2).any(|pair| pair[0] == pair[1]) {
                    return Err("duplicate NACK packet index");
                }
                Ok(())
            }
            Self::ChangeStreamSettings {
                target_bitrate_kbps,
                target_fps,
                ..
            } => {
                if !(crate::MIN_VIDEO_KBPS..=crate::MAX_VIDEO_KBPS).contains(target_bitrate_kbps) {
                    return Err("target bitrate out of range");
                }
                if !(crate::MIN_FPS..=crate::MAX_FPS).contains(target_fps) {
                    return Err("target fps out of range");
                }
                Ok(())
            }
            Self::ClientStats {
                packet_loss_rate, ..
            } => {
                if !packet_loss_rate.is_finite() || !(0.0..=1.0).contains(packet_loss_rate) {
                    return Err("packet_loss_rate out of range");
                }
                Ok(())
            }
            Self::SetPrivacyDisplay {
                enabled,
                width,
                height,
                refresh_rate,
                ..
            } => {
                if *enabled && (!crate::valid_stream_size(*width, *height) || *refresh_rate == 0) {
                    return Err("invalid privacy display mode");
                }
                Ok(())
            }
            Self::PrivacyDisplayAck {
                enabled,
                width,
                height,
                ..
            } => {
                if *enabled && !crate::valid_stream_size(*width, *height) {
                    return Err("invalid privacy display dimensions");
                }
                Ok(())
            }
            Self::ClipboardSync {
                packet: ClipboardPacket::Data { meta, bytes, .. },
                ..
            } => {
                meta.validate()?;
                if bytes.is_empty() {
                    return Err("clipboard fragment must be non-empty");
                }
                Ok(())
            }
            Self::HudReport {
                monitors,
                video_kbps,
                fps,
                ..
            } => {
                if let Some(list) = monitors {
                    if list.len() > 32 || list.iter().any(|&(w, h)| !crate::valid_stream_size(w, h))
                    {
                        return Err("invalid monitor list in HUD report");
                    }
                }
                if *video_kbps > crate::MAX_VIDEO_KBPS {
                    return Err("HUD report video_kbps out of range");
                }
                if !(crate::MIN_FPS..=crate::MAX_FPS).contains(fps) {
                    return Err("HUD report fps out of range");
                }
                Ok(())
            }
            Self::Capabilities { session_id, .. } => {
                if *session_id == 0 {
                    return Err("capabilities session_id must be non-zero");
                }
                Ok(())
            }
            Self::Transfer {
                session_id,
                id,
                packet,
            } => {
                if *session_id == 0 || *id == 0 || !packet.valid() {
                    return Err("invalid transfer message");
                }
                Ok(())
            }
            Self::CursorShape {
                session_id,
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_zstd,
            } => validate_cursor_shape(
                *session_id,
                *shape_id,
                *width,
                *height,
                *hotspot_x,
                *hotspot_y,
                rgba_zstd,
            ),
            Self::CursorState {
                session_id,
                shape_id,
                ..
            } => validate_cursor_state(*session_id, *shape_id),
            _ => Ok(()),
        }
    }

    /// Быстрая бинарная сериализация сообщения управления
    pub fn to_bytes(&self) -> Result<Vec<u8>, bincode::Error> {
        let mut bytes = Vec::with_capacity(128);
        self.write_body(&mut bytes)?;
        Ok(bytes)
    }

    fn write_body(&self, bytes: &mut Vec<u8>) -> Result<(), bincode::Error> {
        self.validate_extension(&[])?;
        let start = bytes.len();
        let trailer_len = match self {
            Self::ServerHello(h) if h.video_port != default_video_port() => 4,
            _ => 0,
        };
        let body_limit = MAX_CONTROL_PACKET_SIZE.saturating_sub(trailer_len);
        if let Err(err) = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(body_limit)
            .serialize_into(&mut *bytes, self)
        {
            bytes.truncate(start);
            return Err(err);
        }
        if let Self::ServerHello(h) = self {
            if h.video_port != default_video_port() {
                bytes.extend_from_slice(b"VP");
                bytes.extend_from_slice(&h.video_port.to_be_bytes());
            }
        }
        if (bytes.len() - start) as u64 > MAX_CONTROL_PACKET_SIZE {
            bytes.truncate(start);
            return Err(bincode::ErrorKind::SizeLimit.into());
        }
        Ok(())
    }

    fn validate_extension(&self, tail: &[u8]) -> Result<(), bincode::Error> {
        let valid = match self {
            Self::Transfer {
                session_id,
                id,
                packet,
            } => *session_id != 0 && *id != 0 && packet.valid(),
            Self::Capabilities { session_id, .. } => *session_id != 0,
            Self::CursorShape {
                session_id,
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_zstd,
            } => validate_cursor_shape(
                *session_id,
                *shape_id,
                *width,
                *height,
                *hotspot_x,
                *hotspot_y,
                rgba_zstd,
            )
            .is_ok(),
            Self::CursorState {
                session_id,
                shape_id,
                ..
            } => validate_cursor_state(*session_id, *shape_id).is_ok(),
            _ => return Ok(()),
        };
        if valid && tail.is_empty() {
            Ok(())
        } else {
            Err(bincode::ErrorKind::Custom("invalid v3 extension".into()).into())
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, bincode::Error> {
        if bytes.len() as u64 > MAX_CONTROL_PACKET_SIZE {
            return Err(bincode::ErrorKind::SizeLimit.into());
        }
        let mut tail = bytes;
        let mut message: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(MAX_CONTROL_PACKET_SIZE)
            .deserialize_from(&mut tail)?;
        if let Self::ServerHello(hello) = &mut message {
            match tail {
                [] => {}
                [b'V', b'P', hi, lo] => {
                    hello.video_port = u16::from_be_bytes([*hi, *lo]);
                    tail = &[];
                }
                _ => {
                    return Err(
                        bincode::ErrorKind::Custom("invalid ServerHello trailer".into()).into(),
                    );
                }
            }
        } else if !tail.is_empty() {
            return Err(bincode::ErrorKind::Custom("unexpected trailing bytes".into()).into());
        }
        message.validate_extension(tail)?;
        Ok(message)
    }

    pub fn to_packet(&self) -> Result<Vec<u8>, bincode::Error> {
        let mut buf = Vec::with_capacity(128);
        buf.push(crate::packet::MSG_TYPE_CONTROL);
        self.write_body(&mut buf)?;
        Ok(buf)
    }

    pub fn from_packet(packet: &[u8]) -> Result<Self, bincode::Error> {
        if packet.first() == Some(&crate::packet::MSG_TYPE_CONTROL) {
            Self::from_bytes(&packet[1..])
        } else {
            Err(bincode::ErrorKind::Custom(
                "Пакет не содержит префикс MSG_TYPE_CONTROL".to_string(),
            )
            .into())
        }
    }

    /// Извлечь session_id из любого варианта ControlMessage (кроме Hello)
    pub fn session_id(&self) -> Option<u64> {
        match self {
            Self::BandwidthTest { .. }
            | Self::ClientHello(_)
            | Self::ClientHelloWithRate { .. }
            | Self::ClientHelloWithSize { .. } => None,
            Self::ServerHello(h) => Some(h.session_id),
            Self::RequestKeyframe { session_id, .. } => Some(*session_id),
            Self::Nack { session_id, .. } => Some(*session_id),
            Self::ChangeStreamSettings { session_id, .. } => Some(*session_id),
            Self::ClientStats { session_id, .. } => Some(*session_id),
            Self::Disconnect { session_id, .. } => Some(*session_id),
            Self::Ping { session_id, .. } => Some(*session_id),
            Self::Pong { session_id, .. } => Some(*session_id),
            Self::SwitchMonitor { session_id, .. } => Some(*session_id),
            Self::SwitchMonitorAck { session_id, .. } => Some(*session_id),
            Self::SetPrivacyDisplay { session_id, .. } => Some(*session_id),
            Self::PrivacyDisplayAck { session_id, .. } => Some(*session_id),
            Self::SetMicEnabled { session_id, .. } => Some(*session_id),
            Self::StreamProbe { session_id, .. }
            | Self::StreamReport { session_id, .. }
            | Self::MicStatusAck { session_id, .. } => Some(*session_id),
            Self::HostAudioAck { session_id, .. }
            | Self::SetHostAudioEnabled { session_id, .. } => Some(*session_id),
            Self::HudProbe { session_id, .. }
            | Self::Capabilities { session_id, .. }
            | Self::Transfer { session_id, .. }
            | Self::CursorShape { session_id, .. }
            | Self::CursorState { session_id, .. }
            | Self::HudReport { session_id, .. }
            | Self::ClipboardSync { session_id, .. }
            | Self::Clipboard { session_id, .. }
            | Self::SetLocalCursor { session_id, .. } => Some(*session_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_credentials_and_clipboard_without_changing_packets() {
        const TOKEN: u64 = 0x1234_5678_9012_3456;
        const SECRET: &str = "private fixture";
        let hello = ClientHello {
            client_token: TOKEN,
            ..Default::default()
        };
        let data = ClipboardPacket::Data {
            meta: ClipboardMeta {
                id: 1,
                base: 0,
                kind: ClipboardKind::Text,
                raw: SECRET.len() as u32,
                size: SECRET.len() as u32,
                crc: 0,
            },
            index: 0,
            bytes: SECRET.as_bytes().to_vec(),
        };
        let check = |value: &dyn std::fmt::Debug| {
            for output in [
                format!("{value:?}"),
                format!("{value:#?}"),
                format!("{value:x?}"),
            ] {
                assert!(output.contains("redacted"));
                assert!(!output.contains(&TOKEN.to_string()));
                assert!(!output.contains(&format!("{TOKEN:x}")));
                assert!(!output.contains(SECRET));
                assert!(!output.contains("112, 114"));
            }
        };
        check(&hello);
        check(&data);
        for (index, message) in [
            (0u32, ControlMessage::ClientHello(hello.clone())),
            (
                12,
                ControlMessage::Clipboard {
                    session_id: 1,
                    serial: 2,
                    ack: 0,
                    text: Some(SECRET.into()),
                },
            ),
            (
                13,
                ControlMessage::ClientHelloWithRate {
                    hello: hello.clone(),
                    video_kbps: 1000,
                },
            ),
            (
                14,
                ControlMessage::ClientHelloWithSize {
                    hello,
                    video_kbps: 1000,
                    size: StreamSize::P540,
                },
            ),
            (
                24,
                ControlMessage::ClipboardSync {
                    session_id: 1,
                    packet: data,
                },
            ),
        ] {
            check(&message);
            let bytes = message.to_bytes().unwrap();
            assert_eq!(bytes[..4], index.to_le_bytes());
            let decoded = ControlMessage::from_bytes(&bytes).unwrap();
            check(&decoded);
            assert_eq!(decoded.to_bytes().unwrap(), bytes);
            match decoded {
                ControlMessage::ClientHello(h)
                | ControlMessage::ClientHelloWithRate { hello: h, .. }
                | ControlMessage::ClientHelloWithSize { hello: h, .. } => {
                    assert_eq!(h.client_token, TOKEN)
                }
                ControlMessage::Clipboard { text, .. } => assert_eq!(text.as_deref(), Some(SECRET)),
                ControlMessage::ClipboardSync {
                    packet: ClipboardPacket::Data { bytes, .. },
                    ..
                } => assert_eq!(bytes, SECRET.as_bytes()),
                _ => panic!("unexpected packet"),
            }
        }
    }

    #[test]
    fn hello_version_matches_media_version() {
        assert_eq!(ClientHello::default().protocol_version, 3);
        assert_eq!(
            ServerHello::default().protocol_version,
            u32::from(crate::PROTOCOL_VERSION)
        );
    }

    #[test]
    fn hello_v1_golden_packets() {
        let client = ControlMessage::ClientHello(ClientHello {
            protocol_version: 1,
            client_name: "C".into(),
            client_version: "1".into(),
            client_token: 7,
            supported_codecs: vec![VideoCodec::H264, VideoCodec::HEVC],
            preferred_codec: Some(VideoCodec::HEVC),
            ..Default::default()
        });
        let server = ControlMessage::ServerHello(ServerHello {
            protocol_version: 1,
            server_name: "S".into(),
            server_version: "1".into(),
            session_id: 9,
            selected_codec: VideoCodec::HEVC,
            ..Default::default()
        });
        for (msg, hex) in [
            (
                client,
                concat!(
                    "01 00000000 0100000000000000 43 0100000000000000 31 ",
                    "01000000 0700000000000000 0200000000000000 00000000 01000000 01 01000000 ",
                    "80070000 38040000 3c000000 3c000000 01 0000803f 80bb 01"
                ),
            ),
            (
                server,
                concat!(
                    "01 01000000 0100000000000000 53 0100000000000000 31 ",
                    "01000000 0900000000000000 01000000 01000000 80070000 38040000 3c000000 01"
                ),
            ),
        ] {
            let hex = hex.replace(' ', "");
            let bytes: Vec<_> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            assert_eq!(msg.to_packet().unwrap(), bytes);
            let mut v2 = bytes.clone();
            v2[23] = 2;
            let decoded = ControlMessage::from_packet(&v2).unwrap();
            assert!(
                matches!(&decoded, ControlMessage::ClientHello(h) if h.protocol_version == 2)
                    || matches!(&decoded, ControlMessage::ServerHello(h) if h.protocol_version == 2)
            );
            assert_eq!(decoded.to_packet().unwrap(), v2);
            assert_eq!(
                ControlMessage::from_packet(&bytes)
                    .unwrap()
                    .to_packet()
                    .unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn control_message_bincode_v1_variants_roundtrip() {
        let pong = ControlMessage::Pong {
            session_id: 17,
            sequence: 42,
            send_timestamp_us: 123,
        };
        let legacy = bincode::serialize(&(8u32, 17u64, 42u32, 123u64)).unwrap();
        assert_eq!(pong.to_bytes().unwrap(), legacy);
        assert_eq!(
            ControlMessage::from_bytes(&legacy).unwrap().session_id(),
            Some(17)
        );
        let cursor = ControlMessage::SetLocalCursor {
            session_id: 17,
            enabled: true,
        };
        assert_eq!(
            cursor.to_bytes().unwrap(),
            bincode::serialize(&(11u32, 17u64, true)).unwrap()
        );
    }

    #[test]
    fn stream_request_always_sends_exact_video_rate_for_native() {
        for mbps in [1, 2, 5, 8, 10, 25, 60, 100] {
            for target_fps in [15, 30, 60, 120, 144] {
                let hello = ClientHello {
                    target_fps,
                    ..Default::default()
                };
                let rate = crate::video_kbps(mbps);
                let msg = ControlMessage::stream_request(hello, rate, StreamSize::Native);
                let bytes = msg.to_packet().unwrap();
                assert_eq!(bytes[1..5], 13u32.to_le_bytes());
                let decoded = ControlMessage::from_packet(&bytes).unwrap();
                assert_eq!(decoded.session_id(), None);
                assert!(decoded.validate().is_ok());
                assert!(matches!(
                    decoded,
                    ControlMessage::ClientHelloWithRate { hello, video_kbps }
                        if hello.target_fps == target_fps && video_kbps == rate
                ));
            }
        }
    }

    #[test]
    fn legacy_client_hello_discriminant_and_decode_compat() {
        let hello = ClientHello {
            client_token: 42,
            target_fps: 60,
            ..Default::default()
        };
        let packet = ControlMessage::ClientHello(hello).to_packet().unwrap();
        assert_eq!(packet[0], crate::packet::MSG_TYPE_CONTROL);
        assert_eq!(packet[1..5], 0u32.to_le_bytes());
        let decoded = ControlMessage::from_packet(&packet).unwrap();
        assert_eq!(decoded.session_id(), None);
        assert!(decoded.validate().is_ok());
        assert!(matches!(
            decoded,
            ControlMessage::ClientHello(h)
                if h.client_token == 42
                    && h.protocol_version == u32::from(crate::PROTOCOL_VERSION)
                    && h.target_fps == 60
        ));
    }

    #[test]
    fn scale_limits_are_even_and_orientation_aware() {
        use StreamSize::*;
        assert_eq!(P540.fit((1920, 1080)), (960, 540));
        assert_eq!(P720.fit((1080, 1920)), (720, 1280));
        assert_eq!(P720.fit((1600, 1200)), (960, 720));
        assert_eq!(P720.fit((3440, 1440)), (1280, 536));
        assert_eq!(P540.fit((320, 240)), (320, 240));
        for size in [P540, P720] {
            let request = ControlMessage::stream_request(ClientHello::default(), 2000, size);
            let decoded = ControlMessage::from_packet(&request.to_packet().unwrap()).unwrap();
            assert_eq!(decoded.session_id(), None);
            assert!(
                matches!(decoded,ControlMessage::ClientHelloWithSize{size:s,video_kbps:2000,..} if s==size)
            );
        }
    }

    #[test]
    fn privacy_display_messages_roundtrip_and_preserve_legacy_indices() {
        let req = ControlMessage::SetPrivacyDisplay {
            session_id: 99,
            enabled: true,
            width: 2560,
            height: 1600,
            refresh_rate: 120,
        };
        let req_bytes = req.to_packet().unwrap();
        let req_decoded = ControlMessage::from_packet(&req_bytes).unwrap();
        assert_eq!(req_decoded.session_id(), Some(99));
        assert!(matches!(
            req_decoded,
            ControlMessage::SetPrivacyDisplay {
                session_id: 99,
                enabled: true,
                width: 2560,
                height: 1600,
                refresh_rate: 120,
            }
        ));

        for error in [None, Some("SudoVDA driver not installed".to_string())] {
            let ack = ControlMessage::PrivacyDisplayAck {
                session_id: 99,
                enabled: error.is_none(),
                width: 2560,
                height: 1600,
                error: error.clone(),
            };
            let ack_bytes = ack.to_packet().unwrap();
            let ack_decoded = ControlMessage::from_packet(&ack_bytes).unwrap();
            assert_eq!(ack_decoded.session_id(), Some(99));
            assert!(matches!(
                ack_decoded,
                ControlMessage::PrivacyDisplayAck {
                    session_id: 99,
                    width: 2560,
                    height: 1600,
                    error: ref decoded_err,
                    ..
                } if *decoded_err == error
            ));
        }
    }
}

#[test]
fn video_port_trailer_keeps_legacy_hello_compatible() {
    for video_port in [48000, 55555] {
        let msg = ControlMessage::ServerHello(ServerHello {
            video_port,
            ..Default::default()
        });
        let packet = msg.to_packet().unwrap();
        assert_eq!(&packet[1..], msg.to_bytes().unwrap());
        let ControlMessage::ServerHello(reply) = ControlMessage::from_packet(&packet).unwrap()
        else {
            panic!()
        };
        assert_eq!(reply.video_port, video_port);
        if video_port != default_video_port() {
            assert!(ControlMessage::from_packet(&packet[..packet.len() - 1]).is_err());
        }
    }
}

#[test]
fn control_size_bounds_and_trailing_bytes_are_enforced() {
    let limit = MAX_CONTROL_PACKET_SIZE as usize;
    // Disconnect header: 4-byte discriminant + 8-byte session_id + 8-byte string len = 20 bytes.
    let exact = ControlMessage::Disconnect {
        session_id: 1,
        reason: "a".repeat(limit - 20),
    };
    let exact_bytes = exact.to_bytes().unwrap();
    assert_eq!(exact_bytes.len(), limit);
    assert!(ControlMessage::from_bytes(&exact_bytes).is_ok());

    let oversize = ControlMessage::Disconnect {
        session_id: 1,
        reason: "a".repeat(limit - 19),
    };
    assert!(oversize.to_bytes().is_err());
    assert!(oversize.to_packet().is_err());

    let mut oversized_wire = exact_bytes.clone();
    oversized_wire.push(0);
    assert!(ControlMessage::from_bytes(&oversized_wire).is_err());

    let ping = ControlMessage::Ping {
        session_id: 1,
        sequence: 2,
        send_timestamp_us: 3,
    };
    let mut ping_trailing = ping.to_bytes().unwrap();
    ping_trailing.push(0xAA);
    assert!(ControlMessage::from_bytes(&ping_trailing).is_err());

    let mut hello_base = ControlMessage::ServerHello(ServerHello {
        server_name: String::new(),
        server_version: String::new(),
        video_port: 55555,
        ..Default::default()
    });
    if let ControlMessage::ServerHello(ref mut h) = hello_base {
        let bare = bincode::serialize(h).unwrap();
        let pad = (limit - 4 - 4) - bare.len();
        h.server_name.push_str(&"b".repeat(pad));
    }
    let hello_exact = hello_base.to_bytes().unwrap();
    assert_eq!(hello_exact.len(), limit);
    assert!(matches!(
        ControlMessage::from_bytes(&hello_exact).unwrap(),
        ControlMessage::ServerHello(h) if h.video_port == 55555
    ));

    if let ControlMessage::ServerHello(ref mut h) = hello_base {
        h.server_name.push('c');
    }
    assert!(hello_base.to_bytes().is_err());

    let default_hello = ControlMessage::ServerHello(ServerHello::default())
        .to_bytes()
        .unwrap();
    for bad_tail in [
        &b"V"[..],
        &b"VP"[..],
        &b"VP\x00"[..],
        &b"VP\x00\x01\x02"[..],
        &b"\x00"[..],
    ] {
        let mut wire = default_hello.clone();
        wire.extend_from_slice(bad_tail);
        assert!(ControlMessage::from_bytes(&wire).is_err());
    }
    let mut explicit_port = default_hello.clone();
    explicit_port.extend_from_slice(b"VP\xbb\x80");
    assert!(matches!(
        ControlMessage::from_bytes(&explicit_port).unwrap(),
        ControlMessage::ServerHello(h) if h.video_port == 48000
    ));
    let mut oversized_default_hello = ControlMessage::ServerHello(ServerHello {
        server_name: String::new(),
        server_version: String::new(),
        ..Default::default()
    });
    if let ControlMessage::ServerHello(ref mut h) = oversized_default_hello {
        let bare = bincode::serialize(h).unwrap();
        h.server_name
            .push_str(&"x".repeat((limit - 5) - bare.len()));
    }
    let mut body_4095_plus_vp = oversized_default_hello.to_bytes().unwrap();
    assert_eq!(body_4095_plus_vp.len(), limit - 1);
    body_4095_plus_vp.extend_from_slice(b"VP\xd9\x03");
    assert_eq!(body_4095_plus_vp.len(), limit + 3);
    assert!(ControlMessage::from_bytes(&body_4095_plus_vp).is_err());
}

#[test]
fn control_message_semantic_validation_and_keyframe_reason_roundtrip() {
    for reason in [
        KeyframeReason::Startup,
        KeyframeReason::PacketLoss,
        KeyframeReason::DecoderReset,
        KeyframeReason::StreamChange,
        KeyframeReason::UserRequest,
    ] {
        let rendered = reason.to_string();
        assert_eq!(KeyframeReason::from(rendered.as_str()), reason);
        assert_eq!(KeyframeReason::from(rendered.to_ascii_lowercase()), reason);
        assert_eq!(KeyframeReason::from(rendered.to_ascii_uppercase()), reason);
    }
    assert_eq!(
        KeyframeReason::from("decoder reset"),
        KeyframeReason::DecoderReset
    );
    assert_eq!(
        KeyframeReason::from("decoder queue overflow"),
        KeyframeReason::DecoderReset
    );
    assert_eq!(
        KeyframeReason::from("stream change"),
        KeyframeReason::StreamChange
    );
    assert_eq!(
        KeyframeReason::from("user request"),
        KeyframeReason::UserRequest
    );
    assert_eq!(KeyframeReason::from("user"), KeyframeReason::UserRequest);
    assert_eq!(
        KeyframeReason::from("unexpected"),
        KeyframeReason::PacketLoss
    );

    assert!(ControlMessage::ClientHello(ClientHello {
        video_port: 0,
        ..Default::default()
    })
    .validate()
    .is_ok());

    for bad_dpi in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.0] {
        assert!(ControlMessage::ClientHello(ClientHello {
            dpi_scale: bad_dpi,
            ..Default::default()
        })
        .validate()
        .is_err());
    }
    for bad_loss in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
        assert!(ControlMessage::ClientStats {
            session_id: 1,
            rtt_us: 1000,
            jitter_us: 100,
            decode_latency_us: 100,
            render_latency_us: 100,
            packet_loss_rate: bad_loss,
            nack_sent_count: 0,
        }
        .validate()
        .is_err());
    }
    assert!(ControlMessage::ServerHello(ServerHello {
        video_port: 0,
        ..Default::default()
    })
    .validate()
    .is_err());
    assert!(ControlMessage::ServerHello(ServerHello {
        target_fps: crate::MIN_FPS - 1,
        ..Default::default()
    })
    .validate()
    .is_err());
    assert!(ControlMessage::ServerHello(ServerHello {
        width: 1921,
        height: 1080,
        ..Default::default()
    })
    .validate()
    .is_err());

    assert!(ControlMessage::Nack {
        session_id: 1,
        frame_id: 1,
        missing_packet_indices: vec![],
    }
    .validate()
    .is_err());
    assert!(ControlMessage::Nack {
        session_id: 1,
        frame_id: 1,
        missing_packet_indices: vec![1, 1],
    }
    .validate()
    .is_err());
    assert!(ControlMessage::Nack {
        session_id: 1,
        frame_id: 1,
        missing_packet_indices: (0..=(MAX_NACK_INDICES as u16)).collect(),
    }
    .validate()
    .is_err());
    assert!(ControlMessage::Nack {
        session_id: 1,
        frame_id: 1,
        missing_packet_indices: vec![crate::MAX_PACKETS_PER_FRAME as u16],
    }
    .validate()
    .is_err());
    assert!(ControlMessage::Nack {
        session_id: 1,
        frame_id: 1,
        missing_packet_indices: (0..(MAX_NACK_INDICES as u16)).collect(),
    }
    .validate()
    .is_ok());

    let clip_msg = |meta: ClipboardMeta, bytes: Vec<u8>| ControlMessage::ClipboardSync {
        session_id: 1,
        packet: ClipboardPacket::Data {
            meta,
            index: 0,
            bytes,
        },
    };
    let good_meta = ClipboardMeta {
        id: 1,
        base: 0,
        kind: ClipboardKind::Text,
        raw: 16,
        size: 16,
        crc: 0,
    };
    assert!(clip_msg(good_meta, vec![1]).validate().is_ok());
    assert!(clip_msg(
        ClipboardMeta {
            raw: u32::MAX,
            ..good_meta
        },
        vec![1]
    )
    .validate()
    .is_err());
    assert!(clip_msg(
        ClipboardMeta {
            size: MAX_CLIPBOARD_WIRE_BYTES + 1,
            raw: MAX_CLIPBOARD_IMAGE_BYTES,
            kind: ClipboardKind::Dib,
            ..good_meta
        },
        vec![1]
    )
    .validate()
    .is_err());
    assert!(clip_msg(
        ClipboardMeta {
            size: 17,
            ..good_meta
        },
        vec![1]
    )
    .validate()
    .is_err());
    assert!(clip_msg(good_meta, vec![]).validate().is_err());

    assert!(ControlMessage::ChangeStreamSettings {
        session_id: 1,
        target_bitrate_kbps: crate::MAX_VIDEO_KBPS + 1,
        target_fps: 60,
    }
    .validate()
    .is_err());
    assert!(ControlMessage::BandwidthTest { step: 1 }
        .session_id()
        .is_none());
    let direct = bincode::serialize(&ServerHello {
        video_port: 55555,
        ..Default::default()
    })
    .unwrap();
    let decoded_direct: ServerHello = bincode::deserialize(&direct).unwrap();
    assert_eq!(decoded_direct.video_port, default_video_port());
}

#[test]
fn cursor_constants_and_discriminants_preserve_existing_indices() {
    assert_eq!(CAP_FILES, 1);
    assert_eq!(CAP_FILES, crate::transfer::FILES);
    assert_eq!(CAP_CURSOR, 1 << 1);
    assert_eq!(MAX_CURSOR_DIM, 128);
    assert_eq!(MAX_CURSOR_COMPRESSED_BYTES, 3584);

    let cases: &[(u32, ControlMessage)] = &[
        (0, ControlMessage::ClientHello(ClientHello::default())),
        (1, ControlMessage::ServerHello(ServerHello::default())),
        (
            2,
            ControlMessage::RequestKeyframe {
                session_id: 1,
                reason: KeyframeReason::Startup,
            },
        ),
        (
            11,
            ControlMessage::SetLocalCursor {
                session_id: 1,
                enabled: true,
            },
        ),
        (
            26,
            ControlMessage::HudReport {
                session_id: 1,
                monitors: None,
                selected: 0,
                privacy: false,
                restore_failed: false,
                video_kbps: 1000,
                fps: 60,
                cable: None,
            },
        ),
        (
            27,
            ControlMessage::Capabilities {
                session_id: 1,
                bits: CAP_FILES | CAP_CURSOR,
                reply: false,
            },
        ),
        (
            28,
            ControlMessage::Transfer {
                session_id: 1,
                id: 1,
                packet: crate::transfer::Packet::Accept,
            },
        ),
        (
            29,
            ControlMessage::CursorShape {
                session_id: 1,
                shape_id: 99,
                width: 32,
                height: 32,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_zstd: vec![0x28, 0xB5, 0x2F, 0xFD],
            },
        ),
        (
            30,
            ControlMessage::CursorState {
                session_id: 1,
                shape_id: 99,
                x: -10,
                y: 250,
                visible: true,
            },
        ),
    ];

    for (expected_idx, msg) in cases {
        let bytes = msg.to_bytes().expect("serialize");
        assert_eq!(bytes[..4], expected_idx.to_le_bytes());
        let decoded = ControlMessage::from_bytes(&bytes).expect("deserialize");
        assert_eq!(decoded.to_bytes().expect("reserialize"), bytes);
    }
}

#[test]
fn cursor_messages_roundtrip_debug_and_validate_bounds() {
    let max_payload = vec![0xAB; MAX_CURSOR_COMPRESSED_BYTES];
    let shape = ControlMessage::CursorShape {
        session_id: 42,
        shape_id: 0x1234_5678,
        width: MAX_CURSOR_DIM,
        height: MAX_CURSOR_DIM,
        hotspot_x: MAX_CURSOR_DIM - 1,
        hotspot_y: MAX_CURSOR_DIM - 1,
        rgba_zstd: max_payload.clone(),
    };
    assert_eq!(shape.session_id(), Some(42));
    assert!(shape.validate().is_ok());

    let shape_pkt = shape.to_packet().expect("serialize max cursor shape");
    assert!(shape_pkt.len() <= MAX_CONTROL_PACKET_SIZE as usize);
    let shape_dbg = format!("{shape:?}");
    assert!(shape_dbg.contains("rgba_zstd_len"));
    assert!(shape_dbg.contains(&MAX_CURSOR_COMPRESSED_BYTES.to_string()));
    assert!(!shape_dbg.contains("171, 171"));

    let decoded_shape = ControlMessage::from_packet(&shape_pkt).expect("decode cursor shape");
    assert!(matches!(
        decoded_shape,
        ControlMessage::CursorShape {
            session_id: 42,
            shape_id: 0x1234_5678,
            width: MAX_CURSOR_DIM,
            height: MAX_CURSOR_DIM,
            hotspot_x,
            hotspot_y,
            ref rgba_zstd,
        } if hotspot_x == MAX_CURSOR_DIM - 1
            && hotspot_y == MAX_CURSOR_DIM - 1
            && rgba_zstd == &max_payload
    ));

    let mut trailing_shape = shape_pkt.clone();
    trailing_shape.push(0);
    assert!(ControlMessage::from_packet(&trailing_shape).is_err());

    let invalid_shapes = [
        ControlMessage::CursorShape {
            session_id: 0,
            shape_id: 1,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 0,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 0,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: MAX_CURSOR_DIM + 1,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: MAX_CURSOR_DIM + 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: 16,
            hotspot_x: 16,
            hotspot_y: 0,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 16,
            rgba_zstd: vec![1],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![],
        },
        ControlMessage::CursorShape {
            session_id: 1,
            shape_id: 1,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_zstd: vec![1; MAX_CURSOR_COMPRESSED_BYTES + 1],
        },
    ];
    for bad in invalid_shapes {
        assert!(bad.validate().is_err());
        assert!(bad.to_bytes().is_err());
        let raw = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(&bad)
            .expect("raw bincode encode");
        assert!(ControlMessage::from_bytes(&raw).is_err());
    }

    let state = ControlMessage::CursorState {
        session_id: 42,
        shape_id: 7,
        x: -120,
        y: 840,
        visible: false,
    };
    assert_eq!(state.session_id(), Some(42));
    assert!(state.validate().is_ok());
    let state_pkt = state.to_packet().expect("serialize cursor state");
    let decoded_state = ControlMessage::from_packet(&state_pkt).expect("decode cursor state");
    assert!(matches!(
        decoded_state,
        ControlMessage::CursorState {
            session_id: 42,
            shape_id: 7,
            x: -120,
            y: 840,
            visible: false,
        }
    ));
    let mut trailing_state = state_pkt;
    trailing_state.push(0xFF);
    assert!(ControlMessage::from_packet(&trailing_state).is_err());

    for bad_state in [
        ControlMessage::CursorState {
            session_id: 0,
            shape_id: 7,
            x: 0,
            y: 0,
            visible: true,
        },
        ControlMessage::CursorState {
            session_id: 42,
            shape_id: 0,
            x: 0,
            y: 0,
            visible: false,
        },
    ] {
        assert!(bad_state.validate().is_err());
        assert!(bad_state.to_bytes().is_err());
        let raw = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(&bad_state)
            .expect("raw bincode encode");
        assert!(ControlMessage::from_bytes(&raw).is_err());
    }
}
