use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Единый максимальный лимит UDP-фрагментов на один видеокадр для всех компонентов
/// (`FramePacketizer`, `NackBuffer`, `FrameReassembler`).
/// С `DEFAULT_MAX_PAYLOAD_SIZE` (1160 байт): 2048 * 1160 = 2 375 680 байт (~2.27 МиБ) на кадр.
pub const MAX_PACKETS_PER_FRAME: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FramePacketizeError {
    #[error("Размер кадра превышает лимит фрагментов: требуется {required}, максимум {max}")]
    TooManyPackets { required: usize, max: usize },
}

/// Заголовок кодируется через bincode 1.3 с дискриминантом `u32` (атрибут `repr(u8)` влияет только на представление в памяти).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    H264 = 1,
    HEVC = 2,
}

/// Фрагментатор видеокадра на датаграммы подходящего размера под MTU
pub struct FramePacketizer;

impl FramePacketizer {
    /// Рассчитать количество пакетов для заданного размера кадра без ограничения сверху
    #[inline]
    pub fn required_packet_count(frame_len: usize, max_payload_size: usize) -> usize {
        if frame_len == 0 {
            return 0;
        }
        let effective_max = max_payload_size.clamp(1, u16::MAX as usize);
        frame_len.div_ceil(effective_max)
    }

    /// Потоковый итератор по датаграммам с проверкой лимита `MAX_PACKETS_PER_FRAME`
    pub fn try_packetize(
        session_id: u64,
        frame_id: u32,
        timestamp_us: u64,
        is_keyframe: bool,
        frame_data: &[u8],
        max_payload_size: usize,
    ) -> Result<impl Iterator<Item = (super::packet::DatagramHeader, &'_ [u8])>, FramePacketizeError>
    {
        let required = Self::required_packet_count(frame_data.len(), max_payload_size);
        if required > MAX_PACKETS_PER_FRAME {
            return Err(FramePacketizeError::TooManyPackets {
                required,
                max: MAX_PACKETS_PER_FRAME,
            });
        }
        Ok(Self::packetize(
            session_id,
            frame_id,
            timestamp_us,
            is_keyframe,
            frame_data,
            max_payload_size,
        ))
    }

    /// Потоковый итератор по датаграммам без промежуточных выделений памяти.
    /// Кадры крупнее `MAX_PACKETS_PER_FRAME` фрагментов обрезаются до `MAX_PACKETS_PER_FRAME`.
    pub fn packetize(
        session_id: u64,
        frame_id: u32,
        timestamp_us: u64,
        is_keyframe: bool,
        frame_data: &[u8],
        max_payload_size: usize,
    ) -> impl Iterator<Item = (super::packet::DatagramHeader, &'_ [u8])> {
        let effective_max = max_payload_size.clamp(1, u16::MAX as usize);
        let total_packets = if frame_data.is_empty() {
            0
        } else {
            frame_data
                .len()
                .div_ceil(effective_max)
                .min(MAX_PACKETS_PER_FRAME)
        } as u16;

        let mut flags_base = 0u8;
        if is_keyframe {
            flags_base |= super::packet::flags::KEYFRAME;
        }

        let chunks = frame_data.chunks(effective_max).take(MAX_PACKETS_PER_FRAME);
        let total = total_packets;

        chunks.enumerate().map(move |(idx, chunk)| {
            let mut flags = flags_base;
            let packet_index = idx as u16;
            if packet_index + 1 == total {
                flags |= super::packet::flags::LAST_PACKET_IN_FRAME;
            }

            let header = super::packet::DatagramHeader::new(
                session_id,
                super::packet::ChannelId::Video,
                flags,
                frame_id,
                packet_index,
                total,
                timestamp_us,
                chunk.len() as u16,
            );

            (header, chunk)
        })
    }

    /// Запись заголовка и полезной нагрузки в предоставленный вызывающей стороной буфер (Zero Allocation)
    #[inline]
    pub fn write_datagram(
        header: &super::packet::DatagramHeader,
        payload: &[u8],
        out_buf: &mut [u8],
    ) -> usize {
        if usize::from(header.get_payload_len()) != payload.len() {
            return 0;
        }
        let header_bytes = bytemuck::bytes_of(header);
        let total_len = header_bytes.len() + payload.len();
        if out_buf.len() < total_len {
            return 0;
        }
        out_buf[..header_bytes.len()].copy_from_slice(header_bytes);
        out_buf[header_bytes.len()..total_len].copy_from_slice(payload);
        total_len
    }

    /// Запись всех датаграмм кадра в переиспользуемый пул буферов (Zero-Allocation на горячем пути)
    ///
    /// Возвращает количество записанных датаграмм; лишние буферы в `out_packets` сохраняются
    /// для повторного использования без переаллокации внутренней памяти.
    pub fn packetize_into_pool(
        session_id: u64,
        frame_id: u32,
        timestamp_us: u64,
        is_keyframe: bool,
        frame_data: &[u8],
        max_payload_size: usize,
        out_packets: &mut Vec<Vec<u8>>,
    ) -> Result<usize, FramePacketizeError> {
        let effective_max = max_payload_size.clamp(1, u16::MAX as usize);
        let mut count = 0usize;
        for (header, chunk) in Self::try_packetize(
            session_id,
            frame_id,
            timestamp_us,
            is_keyframe,
            frame_data,
            effective_max,
        )? {
            if count == out_packets.len() {
                out_packets.push(Vec::with_capacity(
                    super::packet::DatagramHeader::SIZE + effective_max,
                ));
            }
            let buf = &mut out_packets[count];
            buf.clear();
            buf.extend_from_slice(bytemuck::bytes_of(&header));
            buf.extend_from_slice(chunk);
            count += 1;
        }
        Ok(count)
    }

    /// Разбиение кадра на готовые к отправке датаграммы (для тестов или фолбэка)
    pub fn packetize_to_datagrams(
        session_id: u64,
        frame_id: u32,
        timestamp_us: u64,
        is_keyframe: bool,
        frame_data: &[u8],
        max_payload_size: usize,
    ) -> Vec<Vec<u8>> {
        Self::packetize(
            session_id,
            frame_id,
            timestamp_us,
            is_keyframe,
            frame_data,
            max_payload_size,
        )
        .map(|(header, chunk)| {
            let mut buf = Vec::with_capacity(super::packet::DatagramHeader::SIZE + chunk.len());
            buf.extend_from_slice(bytemuck::bytes_of(&header));
            buf.extend_from_slice(chunk);
            buf
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_packetization_zero_alloc() {
        let fake_frame = vec![42u8; 3000]; // 3000 bytes
        let max_payload = 1000;
        let packets: Vec<_> =
            FramePacketizer::packetize(123456, 100, 1_000_000, true, &fake_frame, max_payload)
                .collect();

        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].0.get_session_id(), 123456);
        assert_eq!(packets[0].0.get_total_packets(), 3);
        assert_eq!(packets[0].0.get_packet_index(), 0);
        assert!(packets[0].0.is_keyframe());
        assert!(!packets[0].0.is_last_packet());
        assert_eq!(packets[0].1.len(), 1000);

        assert_eq!(packets[2].0.get_packet_index(), 2);
        assert!(packets[2].0.is_last_packet());
        assert_eq!(packets[2].1.len(), 1000);

        let mut scratch = [0u8; 1500];
        let bytes_written =
            FramePacketizer::write_datagram(&packets[0].0, packets[0].1, &mut scratch);
        assert_eq!(
            bytes_written,
            super::super::packet::DatagramHeader::SIZE + 1000
        );
    }

    #[test]
    fn pooled_packetization_rejects_overflow_before_mutating_pool() {
        let data = vec![3; MAX_PACKETS_PER_FRAME + 1];
        let mut pool = vec![vec![42]];
        assert!(matches!(
            FramePacketizer::packetize_into_pool(1, 1, 1, true, &data, 1, &mut pool),
            Err(FramePacketizeError::TooManyPackets { .. })
        ));
        assert_eq!(pool, vec![vec![42]]);
        assert_eq!(
            FramePacketizer::packetize_into_pool(1, 1, 1, true, &data[1..], 1, &mut pool).unwrap(),
            MAX_PACKETS_PER_FRAME
        );
    }

    #[test]
    fn test_packetize_into_pool_reuses_capacity() {
        let mut pool: Vec<Vec<u8>> = Vec::new();
        let big_frame = vec![0xAB; 10 * 100];
        let big_count =
            FramePacketizer::packetize_into_pool(77, 1, 1000, true, &big_frame, 100, &mut pool)
                .unwrap();
        assert_eq!(big_count, 10);
        assert_eq!(pool.len(), 10);

        let small_frame = vec![0xCD; 2 * 100];
        let small_count =
            FramePacketizer::packetize_into_pool(77, 2, 2000, false, &small_frame, 100, &mut pool)
                .unwrap();
        assert_eq!(small_count, 2);
        // Ёмкость пула сохраняется после перехода от большого кадра к маленькому
        assert_eq!(pool.len(), 10);

        for (idx, pkt) in pool[..small_count].iter().enumerate() {
            let (hdr, payload) =
                super::super::packet::DatagramHeader::parse(pkt).expect("valid datagram");
            assert_eq!(hdr.get_frame_id(), 2);
            assert_eq!(hdr.get_packet_index(), idx as u16);
            assert_eq!(hdr.get_total_packets(), 2);
            assert!(!hdr.is_keyframe());
            assert_eq!(payload, &[0xCD; 100]);
        }
    }

    #[test]
    fn test_max_packets_per_frame_limit_and_try_packetize() {
        assert_eq!(MAX_PACKETS_PER_FRAME, 2048);

        let payload_size = 100;
        let max_frame = vec![0x5Au8; MAX_PACKETS_PER_FRAME * payload_size];
        let exact_res = FramePacketizer::try_packetize(1, 10, 500, true, &max_frame, payload_size);
        assert!(exact_res.is_ok());
        assert_eq!(exact_res.unwrap().count(), MAX_PACKETS_PER_FRAME);

        let oversize_frame = vec![0x5Au8; MAX_PACKETS_PER_FRAME * payload_size + 1];
        let err =
            match FramePacketizer::try_packetize(1, 11, 600, true, &oversize_frame, payload_size) {
                Ok(_) => panic!("Expected TooManyPackets error"),
                Err(e) => e,
            };
        assert_eq!(
            err,
            FramePacketizeError::TooManyPackets {
                required: MAX_PACKETS_PER_FRAME + 1,
                max: MAX_PACKETS_PER_FRAME,
            }
        );

        let capped: Vec<_> =
            FramePacketizer::packetize(1, 12, 700, true, &oversize_frame, payload_size).collect();
        assert_eq!(capped.len(), MAX_PACKETS_PER_FRAME);
        assert_eq!(
            capped[0].0.get_total_packets() as usize,
            MAX_PACKETS_PER_FRAME
        );
        assert!(capped.last().unwrap().0.is_last_packet());
    }

    #[test]
    fn frame_capacity_and_write_datagram_bounds_match_contract() {
        assert_eq!(
            MAX_PACKETS_PER_FRAME * crate::DEFAULT_MAX_PAYLOAD_SIZE,
            2_375_680
        );
        assert_eq!(FramePacketizer::required_packet_count(0, 100), 0);
        assert_eq!(FramePacketizer::required_packet_count(10, 0), 10);

        let mut pool = Vec::new();
        let count = FramePacketizer::packetize_into_pool(
            1,
            2,
            3,
            true,
            &[7u8; 64],
            u16::MAX as usize + 1024,
            &mut pool,
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            pool[0].capacity(),
            crate::DatagramHeader::SIZE + u16::MAX as usize
        );

        let header = crate::DatagramHeader::new(
            1,
            crate::ChannelId::Video,
            crate::flags::LAST_PACKET_IN_FRAME,
            1,
            0,
            1,
            0,
            4,
        );
        let mut out = [0u8; 64];
        assert_eq!(
            FramePacketizer::write_datagram(&header, &[1, 2], &mut out),
            0
        );
        assert_eq!(
            FramePacketizer::write_datagram(&header, &[1, 2, 3, 4], &mut out),
            crate::DatagramHeader::SIZE + 4
        );
        assert_eq!(
            FramePacketizer::write_datagram(&header, &[1, 2, 3, 4], &mut out[..16]),
            0
        );
    }
}
