use bytemuck::{Pod, Zeroable};
use thiserror::Error;

/// Магическое число заголовка протокола Remote-Ward: 'R' 'W' (0x5257)
pub const PROTOCOL_MAGIC: u16 = 0x5257;

/// Текущая версия бинарного протокола Remote-Ward
pub const PROTOCOL_VERSION: u8 = 3;

/// MTU-1280 safe default video payload size (leaves room for IPv4/IPv6 + UDP + DatagramHeader + AEAD overhead)
pub const DEFAULT_MAX_PAYLOAD_SIZE: usize = 1160;

/// Префикс типа сообщения на канале управления и ввода
pub const MSG_TYPE_CONTROL: u8 = 0x01;
pub const MSG_TYPE_INPUT: u8 = 0x02;

#[derive(Debug, Error)]
pub enum PacketError {
    #[error("Недопустимый размер пакета: ожидалось минимум {expected} байт, получено {actual}")]
    TooSmall { expected: usize, actual: usize },
    #[error("Неверная сигнатура протокола: ожидалось {expected:#06x}, получено {actual:#06x}")]
    InvalidMagic { expected: u16, actual: u16 },
    #[error("Неподдерживаемая версия протокола: ожидалась {expected}, получена {actual}")]
    UnsupportedVersion { expected: u8, actual: u8 },
    #[error("Неизвестный канал: {0}")]
    UnknownChannel(u8),
    #[error("Несоответствие размера полезной нагрузки: в заголовке {declared}, в буфере {actual}")]
    PayloadLengthMismatch { declared: usize, actual: usize },
    #[error("Некорректные поля заголовка: {0}")]
    InvalidHeader(&'static str),
}

/// Compare wrapping 32-bit sequence or frame identifiers using RFC 1982 half-range ordering.
#[inline]
pub const fn is_newer_sequence(new_id: u32, old_id: u32) -> bool {
    (new_id.wrapping_sub(old_id) as i32) > 0
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelId {
    Video = 0,
    AudioHostToClient = 1,
    AudioClientToHost = 2,
    Input = 3,
}

impl TryFrom<u8> for ChannelId {
    type Error = PacketError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0 => Ok(Self::Video),
            1 => Ok(Self::AudioHostToClient),
            2 => Ok(Self::AudioClientToHost),
            3 => Ok(Self::Input),
            unknown => Err(PacketError::UnknownChannel(unknown)),
        }
    }
}

pub mod flags {
    pub const KEYFRAME: u8 = 1 << 0;
    pub const LAST_PACKET_IN_FRAME: u8 = 1 << 1;
    pub const HOLE_PUNCH: u8 = 1 << 3;
    /// Пакет является повторной передачей по NACK-запросу
    pub const RETRANSMIT: u8 = 1 << 4;
    pub const KNOWN_MASK: u8 = KEYFRAME | LAST_PACKET_IN_FRAME | HOLE_PUNCH | RETRANSMIT;
}

/// Фиксированный бинарный заголовок для высокоскоростных датаграмм (Zero-Copy, 40 байт)
///
/// Структура спроектирована так, что каждое поле выровнено по границе своего размера.
/// Добавление нового поля: нужно только изменить `reserved2` и добавить getter/setter.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct DatagramHeader {
    /// Сигнатура PROTOCOL_MAGIC (в Big-Endian: 0x5257)
    pub magic: [u8; 2],
    /// Версия протокола (PROTOCOL_VERSION)
    pub version: u8,
    /// Канал данных (ChannelId)
    pub channel: u8,
    /// Флаги (KEYFRAME, LAST_PACKET_IN_FRAME, HOLE_PUNCH, RETRANSMIT)
    pub flags: u8,
    /// Зарезервировано для выравнивания
    pub reserved: [u8; 3],
    /// Идентификатор активной сессии (Session ID, Big-Endian)
    pub session_id: [u8; 8],
    /// Порядковый номер кадра (Big-Endian)
    pub frame_id: [u8; 4],
    /// Индекс фрагмента в текущем кадре (0..total_packets-1)
    pub packet_index: [u8; 2],
    /// Общее количество фрагментов в данном кадре
    pub total_packets: [u8; 2],
    /// Монотонная метка времени хоста в микросекундах (Big-Endian)
    pub timestamp_us: [u8; 8],
    /// Длина полезной нагрузки, следующей сразу за заголовком
    pub payload_len: [u8; 2],
    /// Выравнивание до 40 байт
    pub reserved2: [u8; 6],
}

impl DatagramHeader {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: u64,
        channel: ChannelId,
        flags: u8,
        frame_id: u32,
        packet_index: u16,
        total_packets: u16,
        timestamp_us: u64,
        payload_len: u16,
    ) -> Self {
        Self {
            magic: PROTOCOL_MAGIC.to_be_bytes(),
            version: PROTOCOL_VERSION,
            channel: channel as u8,
            flags,
            reserved: [0; 3],
            session_id: session_id.to_be_bytes(),
            frame_id: frame_id.to_be_bytes(),
            packet_index: packet_index.to_be_bytes(),
            total_packets: total_packets.to_be_bytes(),
            timestamp_us: timestamp_us.to_be_bytes(),
            payload_len: payload_len.to_be_bytes(),
            reserved2: [0; 6],
        }
    }

    /// Создание специального пакета сопряжения (Hole Punch / NAT traversal)
    pub fn new_hole_punch(session_id: u64) -> Self {
        Self::new(
            session_id,
            ChannelId::Video,
            flags::HOLE_PUNCH,
            0,
            0,
            1,
            0,
            0,
        )
    }

    pub fn get_magic(&self) -> u16 {
        u16::from_be_bytes(self.magic)
    }

    pub fn get_version(&self) -> u8 {
        self.version
    }

    pub fn get_channel(&self) -> Result<ChannelId, PacketError> {
        ChannelId::try_from(self.channel)
    }

    pub fn get_session_id(&self) -> u64 {
        u64::from_be_bytes(self.session_id)
    }

    pub fn get_frame_id(&self) -> u32 {
        u32::from_be_bytes(self.frame_id)
    }

    pub fn get_packet_index(&self) -> u16 {
        u16::from_be_bytes(self.packet_index)
    }

    pub fn get_total_packets(&self) -> u16 {
        u16::from_be_bytes(self.total_packets)
    }

    pub fn get_timestamp_us(&self) -> u64 {
        u64::from_be_bytes(self.timestamp_us)
    }

    pub fn get_payload_len(&self) -> u16 {
        u16::from_be_bytes(self.payload_len)
    }

    pub fn is_keyframe(&self) -> bool {
        (self.flags & flags::KEYFRAME) != 0
    }

    pub fn is_last_packet(&self) -> bool {
        (self.flags & flags::LAST_PACKET_IN_FRAME) != 0
    }

    pub fn is_hole_punch(&self) -> bool {
        (self.flags & flags::HOLE_PUNCH) != 0
    }

    pub fn is_retransmit(&self) -> bool {
        (self.flags & flags::RETRANSMIT) != 0
    }

    /// Сериализация заголовка в срез байтов (Zero-Copy)
    pub fn as_bytes(&self) -> &[u8] {
        bytemuck::bytes_of(self)
    }

    /// Парсинг среза байтов в заголовок без выделения памяти
    pub fn parse(buf: &[u8]) -> Result<(&Self, &[u8]), PacketError> {
        if buf.len() < Self::SIZE {
            return Err(PacketError::TooSmall {
                expected: Self::SIZE,
                actual: buf.len(),
            });
        }

        let (header_bytes, payload) = buf.split_at(Self::SIZE);
        let header: &Self = bytemuck::from_bytes(header_bytes);

        if header.get_magic() != PROTOCOL_MAGIC {
            return Err(PacketError::InvalidMagic {
                expected: PROTOCOL_MAGIC,
                actual: header.get_magic(),
            });
        }

        if header.get_version() != PROTOCOL_VERSION {
            return Err(PacketError::UnsupportedVersion {
                expected: PROTOCOL_VERSION,
                actual: header.get_version(),
            });
        }

        let _ = ChannelId::try_from(header.channel)?;

        if (header.flags & !flags::KNOWN_MASK) != 0 {
            return Err(PacketError::InvalidHeader("unknown flags"));
        }
        if header.reserved != [0; 3] || header.reserved2 != [0; 6] {
            return Err(PacketError::InvalidHeader("non-zero reserved bytes"));
        }
        if header.get_session_id() == 0 {
            return Err(PacketError::InvalidHeader("session_id == 0"));
        }
        let total_packets = header.get_total_packets();
        let packet_index = header.get_packet_index();
        if total_packets == 0
            || usize::from(total_packets) > crate::MAX_PACKETS_PER_FRAME
            || packet_index >= total_packets
        {
            return Err(PacketError::InvalidHeader("invalid packet index/total"));
        }

        let declared_len = header.get_payload_len() as usize;
        if payload.len() != declared_len {
            return Err(PacketError::PayloadLengthMismatch {
                declared: declared_len,
                actual: payload.len(),
            });
        }

        Ok((header, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_header_fixture_is_rejected_without_layout_drift() {
        let legacy = [
            0x52, 0x57, 2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert!(DatagramHeader::parse(&legacy).is_err());
        let mut header = DatagramHeader::new_hole_punch(7);
        header.version = 2;
        assert_eq!(header.as_bytes(), legacy);
    }

    #[test]
    fn test_datagram_header_serialization() {
        assert_eq!(DatagramHeader::SIZE, 40);

        let original = DatagramHeader::new(
            0x1234_5678_9ABC_DEF0,
            ChannelId::Video,
            flags::KEYFRAME | flags::LAST_PACKET_IN_FRAME,
            12345,
            0,
            1,
            9876543210,
            4,
        );

        let mut buffer = Vec::new();
        buffer.extend_from_slice(bytemuck::bytes_of(&original));
        buffer.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // Payload

        let (parsed, payload) = DatagramHeader::parse(&buffer).expect("Must parse header");
        assert_eq!(parsed.get_magic(), PROTOCOL_MAGIC);
        assert_eq!(parsed.get_version(), PROTOCOL_VERSION);
        assert_eq!(parsed.get_session_id(), 0x1234_5678_9ABC_DEF0);
        assert_eq!(parsed.get_channel().unwrap(), ChannelId::Video);
        assert!(parsed.is_keyframe());
        assert!(parsed.is_last_packet());
        assert!(!parsed.is_hole_punch());
        assert_eq!(parsed.get_frame_id(), 12345);
        assert_eq!(parsed.get_packet_index(), 0);
        assert_eq!(parsed.get_total_packets(), 1);
        assert_eq!(parsed.get_timestamp_us(), 9876543210);
        assert_eq!(parsed.get_payload_len(), 4);
        assert_eq!(payload, &[0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn test_hole_punch_header() {
        let hp = DatagramHeader::new_hole_punch(999);
        let bytes = bytemuck::bytes_of(&hp);
        let (parsed, payload) = DatagramHeader::parse(bytes).expect("Must parse hole punch");
        assert!(parsed.is_hole_punch());
        assert_eq!(parsed.get_session_id(), 999);
        assert_eq!(payload.len(), 0);
    }

    #[test]
    fn test_invalid_magic() {
        let mut buffer = vec![0u8; DatagramHeader::SIZE + 10];
        buffer[0] = 0xFF;
        let result = DatagramHeader::parse(&buffer);
        assert!(matches!(result, Err(PacketError::InvalidMagic { .. })));
    }

    #[test]
    fn default_payload_fits_mtu_1280_with_ipv6_and_header() {
        const IPV6_UDP_OVERHEAD: usize = 48;
        const {
            assert!(
                DEFAULT_MAX_PAYLOAD_SIZE + DatagramHeader::SIZE + IPV6_UDP_OVERHEAD + 24 <= 1280,
                "DEFAULT_MAX_PAYLOAD_SIZE must fit inside 1280-byte IPv6 MTU"
            );
        }
    }

    #[test]
    fn parse_rejects_trailing_bytes_and_invalid_header_fields() {
        let valid = DatagramHeader::new(
            42,
            ChannelId::Video,
            flags::LAST_PACKET_IN_FRAME,
            1,
            0,
            1,
            10,
            4,
        );
        let mut with_tail = valid.as_bytes().to_vec();
        with_tail.extend_from_slice(&[1, 2, 3, 4, 5]);
        assert!(matches!(
            DatagramHeader::parse(&with_tail),
            Err(PacketError::PayloadLengthMismatch {
                declared: 4,
                actual: 5
            })
        ));

        let bad_cases = [
            DatagramHeader::new(0, ChannelId::Video, 0, 1, 0, 1, 0, 0),
            DatagramHeader::new(1, ChannelId::Video, 1 << 7, 1, 0, 1, 0, 0),
            DatagramHeader::new(1, ChannelId::Video, 0, 1, 0, 0, 0, 0),
            DatagramHeader::new(1, ChannelId::Video, 0, 1, 1, 1, 0, 0),
            DatagramHeader::new(
                1,
                ChannelId::Video,
                0,
                1,
                0,
                crate::MAX_PACKETS_PER_FRAME as u16 + 1,
                0,
                0,
            ),
            {
                let mut h = DatagramHeader::new(1, ChannelId::Video, 0, 1, 0, 1, 0, 0);
                h.reserved[0] = 1;
                h
            },
            {
                let mut h = DatagramHeader::new(1, ChannelId::Video, 0, 1, 0, 1, 0, 0);
                h.reserved2[5] = 1;
                h
            },
        ];
        for header in bad_cases {
            assert!(matches!(
                DatagramHeader::parse(header.as_bytes()),
                Err(PacketError::InvalidHeader(_))
            ));
        }

        // Zero-length non-hole-punch headers remain accepted for byte accounting callers.
        let empty = DatagramHeader::new(1, ChannelId::AudioHostToClient, 0, 1, 0, 1, 0, 0);
        assert!(DatagramHeader::parse(empty.as_bytes()).is_ok());

        assert!(is_newer_sequence(1, 0));
        assert!(is_newer_sequence(0, u32::MAX));
        assert!(!is_newer_sequence(u32::MAX, 0));
        assert!(!is_newer_sequence(5, 5));
        assert!(is_newer_sequence(1 << 30, 0));
        assert!(!is_newer_sequence(1 << 31, 0));
    }
}
