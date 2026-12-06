//! # NACK — Selective Retransmit для UDP видео
//!
//! Вместо запроса нового IDR-кадра при потере одного пакета, клиент
//! отправляет NACK — запрос повторной отправки конкретных пакетов.
//!
//! ## Алгоритм (серверная сторона — NackBuffer)
//!
//! 1. При отправке каждого пакета — сохраняем копию в кольцевом буфере.
//! 2. При получении NACK — ищем нужные пакеты в буфере и повторно отправляем.
//! 3. Буфер ограничен `MAX_FRAMES_BUFFERED` кадрами.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Максимальное количество кадров в NACK-буфере сервера
pub const MAX_FRAMES_BUFFERED: usize = 8;

/// Максимальное количество пакетов, которые NACK-буфер хранит на кадр
pub const MAX_PACKETS_PER_FRAME: usize = 512;

// ─── Серверная сторона ───────────────────────────────────────────────────────

/// Запись об отправленном пакете для возможной повторной отправки
#[derive(Clone)]
pub struct BufferedPacket {
    pub frame_id: u32,
    pub packet_index: u16,
    /// Полные байты датаграммы (заголовок + полезная нагрузка)
    pub datagram: Vec<u8>,
    pub sent_at: Instant,
}

/// Кольцевой буфер отправленных пакетов на серверной стороне.
///
/// Хранит последние `MAX_FRAMES_BUFFERED` кадров.
/// При получении NACK ищет нужный пакет и возвращает его для повторной отправки.
pub struct NackBuffer {
    /// Кольцевая очередь: (frame_id, created_at, packets)
    frames: VecDeque<(u32, Instant, Vec<BufferedPacket>)>,
    max_frames: usize,
}

impl NackBuffer {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(MAX_FRAMES_BUFFERED),
            max_frames: MAX_FRAMES_BUFFERED,
        }
    }

    pub fn with_capacity(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(max_frames),
            max_frames,
        }
    }

    /// Начать запись нового кадра
    pub fn begin_frame(&mut self, frame_id: u32) {
        // Удаляем самый старый кадр если буфер заполнен
        if self.frames.len() >= self.max_frames {
            self.frames.pop_front();
        }
        self.frames
            .push_back((frame_id, Instant::now(), Vec::with_capacity(32)));
    }

    /// Добавить отправленный пакет в буфер текущего кадра, сразу помечая его копию флагом RETRANSMIT
    pub fn buffer_packet(&mut self, frame_id: u32, packet_index: u16, mut datagram: Vec<u8>) {
        if datagram.len() >= core_protocol::DatagramHeader::SIZE {
            let hdr: &mut core_protocol::DatagramHeader =
                bytemuck::from_bytes_mut(&mut datagram[..core_protocol::DatagramHeader::SIZE]);
            if hdr.get_magic() == core_protocol::PROTOCOL_MAGIC {
                hdr.flags |= core_protocol::flags::RETRANSMIT;
            }
        }
        // Находим запись для этого frame_id
        if let Some((_, _, packets)) = self
            .frames
            .iter_mut()
            .rev()
            .find(|(fid, _, _)| *fid == frame_id)
        {
            if packets.len() < MAX_PACKETS_PER_FRAME {
                packets.push(BufferedPacket {
                    frame_id,
                    packet_index,
                    datagram,
                    sent_at: Instant::now(),
                });
            }
        }
    }

    /// Найти пакеты по NACK-запросу.
    ///
    /// Возвращает список датаграмм готовых к повторной отправке.
    pub fn get_packets_for_nack(&self, frame_id: u32, missing_indices: &[u16]) -> Vec<Vec<u8>> {
        let mut result = Vec::with_capacity(missing_indices.len());

        if let Some((_, _, packets)) = self
            .frames
            .iter()
            .rev()
            .find(|(fid, _, _)| *fid == frame_id)
        {
            for &idx in missing_indices {
                if let Some(pkt) = packets
                    .get(idx as usize)
                    .filter(|p| p.packet_index == idx)
                    .or_else(|| packets.iter().find(|p| p.packet_index == idx))
                {
                    result.push(pkt.datagram.clone());
                }
            }
        }

        result
    }

    /// Вызвать замыкание для каждого найденного по NACK пакета без промежуточных аллокаций
    pub fn for_each_packet_for_nack<F>(
        &self,
        frame_id: u32,
        missing_indices: &[u16],
        mut f: F,
    ) -> usize
    where
        F: FnMut(&[u8]),
    {
        let mut sent = 0usize;
        if let Some((_, _, packets)) = self
            .frames
            .iter()
            .rev()
            .find(|(fid, _, _)| *fid == frame_id)
        {
            for &idx in missing_indices {
                if let Some(pkt) = packets
                    .get(idx as usize)
                    .filter(|p| p.packet_index == idx)
                    .or_else(|| packets.iter().find(|p| p.packet_index == idx))
                {
                    f(&pkt.datagram);
                    sent += 1;
                }
            }
        }
        sent
    }

    /// Удалить кадры старше указанного порога
    pub fn cleanup_old(&mut self, max_age: Duration) {
        self.frames
            .retain(|(_, created_at, _)| created_at.elapsed() < max_age);
    }

    /// Количество кадров в буфере
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}

impl Default for NackBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nack_buffer_retransmit() {
        let mut buffer = NackBuffer::new();

        buffer.begin_frame(1);
        buffer.buffer_packet(1, 0, vec![1, 2, 3]);
        buffer.buffer_packet(1, 1, vec![4, 5, 6]);
        buffer.buffer_packet(1, 2, vec![7, 8, 9]);

        let retransmits = buffer.get_packets_for_nack(1, &[1, 2]);
        assert_eq!(retransmits.len(), 2);
        assert_eq!(retransmits[0], vec![4, 5, 6]);
        assert_eq!(retransmits[1], vec![7, 8, 9]);
    }

    #[test]
    fn test_nack_buffer_max_frames() {
        let mut buffer = NackBuffer::with_capacity(3);

        for i in 0..5u32 {
            buffer.begin_frame(i);
            buffer.buffer_packet(i, 0, vec![i as u8]);
        }

        // Только последние 3 кадра в буфере
        assert_eq!(buffer.frame_count(), 3);
        // Старые кадры 0 и 1 удалены
        assert!(buffer.get_packets_for_nack(0, &[0]).is_empty());
        // Кадры 2, 3, 4 доступны
        assert!(!buffer.get_packets_for_nack(4, &[0]).is_empty());
    }

    #[test]
    fn test_nack_buffer_marks_retransmit_flag() {
        let mut buffer = NackBuffer::new();
        buffer.begin_frame(7);

        let header = core_protocol::DatagramHeader::new(
            42,
            core_protocol::ChannelId::Video,
            core_protocol::flags::LAST_PACKET_IN_FRAME,
            7,
            0,
            1,
            1000,
            4,
        );
        let mut pkt = Vec::with_capacity(core_protocol::DatagramHeader::SIZE + 4);
        pkt.extend_from_slice(header.as_bytes());
        pkt.extend_from_slice(&[1, 2, 3, 4]);

        buffer.buffer_packet(7, 0, pkt);

        let retransmits = buffer.get_packets_for_nack(7, &[0]);
        assert_eq!(retransmits.len(), 1);
        let (parsed, payload) = core_protocol::DatagramHeader::parse(&retransmits[0]).unwrap();
        assert!(parsed.is_retransmit());
        assert!(parsed.is_last_packet());
        assert_eq!(payload, &[1, 2, 3, 4]);
    }
}
