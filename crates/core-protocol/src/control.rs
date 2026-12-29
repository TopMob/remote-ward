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
        match s.to_lowercase().as_str() {
            "startup" => Self::Startup,
            "decoder reset" | "decoder queue overflow" => Self::DecoderReset,
            "stream change" => Self::StreamChange,
            "user" | "user request" => Self::UserRequest,
            _ => Self::PacketLoss,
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

fn default_refresh_rate() -> u32 {
    60
}

mod debug;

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
    #[serde(default = "default_refresh_rate")]
    pub display_refresh_rate: u32,
    #[serde(default)]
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
            video_port: 48000,
            supports_nack: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHello {
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: u32,
    pub session_id: u64,
    pub selected_codec: VideoCodec,
    #[serde(default)]
    pub strategy: StreamingStrategy,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    /// Сервер включил NACK
    pub nack_enabled: bool,
    /// Optional trailer on the wire, so default v1 packets stay byte-identical.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardMeta {
    pub id: u64,
    pub base: u64,
    pub kind: ClipboardKind,
    pub raw: u32,
    pub size: u32,
    pub crc: u32,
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
}

impl ControlMessage {
    pub fn stream_request(hello: ClientHello, video_kbps: u32, size: StreamSize) -> Self {
        if size != StreamSize::Native {
            return Self::ClientHelloWithSize {
                hello,
                video_kbps,
                size,
            };
        }
        // Keep the original handshake for rates supported by legacy peers.
        if hello.target_fps < 30 || !(10_000..=60_000).contains(&video_kbps) {
            Self::ClientHelloWithRate { hello, video_kbps }
        } else {
            Self::ClientHello(hello)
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
        bincode::serialize_into(&mut *bytes, self)?;
        if let Self::ServerHello(h) = self {
            if h.video_port != default_video_port() {
                bytes.extend_from_slice(b"VP");
                bytes.extend_from_slice(&h.video_port.to_be_bytes());
            }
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
            _ => return Ok(()),
        };
        if valid && tail.is_empty() {
            Ok(())
        } else {
            Err(bincode::ErrorKind::Custom("invalid v3 extension".into()).into())
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, bincode::Error> {
        let mut tail = bytes;
        let mut message: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(MAX_CONTROL_PACKET_SIZE)
            .deserialize_from(&mut tail)?;
        if let Self::ServerHello(hello) = &mut message {
            if let Some(port) = tail.strip_prefix(b"VP") {
                let [hi, lo, ..] = port else {
                    return Err(bincode::ErrorKind::Custom("incomplete video port".into()).into());
                };
                hello.video_port = u16::from_be_bytes([*hi, *lo]);
            }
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
    fn stream_request_preserves_legacy_wire_format_and_low_rates() {
        for mbps in [1, 2, 5, 8, 10, 60, 100] {
            for target_fps in [15, 30, 60, 120, 144] {
                let hello = ClientHello {
                    target_fps,
                    ..Default::default()
                };
                let rate = crate::video_kbps(mbps);
                let msg = ControlMessage::stream_request(hello.clone(), rate, StreamSize::Native);
                let bytes = msg.to_packet().unwrap();
                let decoded = ControlMessage::from_packet(&bytes).unwrap();
                assert_eq!(decoded.session_id(), None);
                if target_fps >= 30 && (10..=60).contains(&mbps) {
                    assert_eq!(
                        bytes,
                        ControlMessage::ClientHello(hello).to_packet().unwrap()
                    );
                } else {
                    assert!(
                        matches!(decoded, ControlMessage::ClientHelloWithRate {hello, video_kbps}
                        if hello.target_fps == target_fps && video_kbps == mbps * 1000)
                    );
                }
            }
        }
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
