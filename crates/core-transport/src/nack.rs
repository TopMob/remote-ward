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

const HISTORY_TTL: Duration = Duration::from_millis(150);
const HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_DATAGRAM: usize = 2048 + core_protocol::DatagramHeader::SIZE;

/// Максимальное количество кадров в NACK-буфере сервера
pub const MAX_FRAMES_BUFFERED: usize = 8;

/// Максимальное количество пакетов, которые NACK-буфер хранит на кадр
/// (согласовано с `core_protocol::MAX_PACKETS_PER_FRAME`)
pub const MAX_PACKETS_PER_FRAME: usize = core_protocol::MAX_PACKETS_PER_FRAME;

// ─── Серверная сторона ───────────────────────────────────────────────────────

/// Запись об отправленном пакете для возможной повторной отправки
#[derive(Clone)]
pub struct BufferedPacket {
    pub packet_index: u16,
    /// Полные байты датаграммы (заголовок + полезная нагрузка)
    pub datagram: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct FrameBudget {
    pub sent: usize,
    last_sent: Vec<(u16, Instant)>,
}

impl FrameBudget {
    pub(crate) fn clear(&mut self) {
        self.sent = 0;
        self.last_sent.clear();
    }

    pub(crate) fn last_for(&self, index: u16) -> Option<Instant> {
        self.last_sent
            .iter()
            .find(|(idx, _)| *idx == index)
            .map(|(_, at)| *at)
    }

    pub(crate) fn in_cooldown(&self, index: u16, now: Instant, cooldown: Duration) -> bool {
        self.last_for(index)
            .is_some_and(|last| now.saturating_duration_since(last) < cooldown)
    }

    pub(crate) fn mark_sent(&mut self, index: u16, now: Instant) {
        if let Some((_, at)) = self.last_sent.iter_mut().find(|(idx, _)| *idx == index) {
            *at = now;
        } else {
            self.last_sent.push((index, now));
        }
    }

    pub(crate) fn rollback_unsent(&mut self, unsent: &[(u16, Option<Instant>)]) {
        self.sent = self.sent.saturating_sub(unsent.len());
        for &(index, previous) in unsent {
            if let Some(prev) = previous {
                if let Some((_, at)) = self.last_sent.iter_mut().find(|(idx, _)| *idx == index) {
                    *at = prev;
                } else {
                    self.last_sent.push((index, prev));
                }
            } else if let Some(pos) = self.last_sent.iter().position(|(idx, _)| *idx == index) {
                self.last_sent.swap_remove(pos);
            }
        }
    }
}

struct PacketEntry {
    packet_index: u16,
    offset: usize,
    len: usize,
}

struct NackFrameSlot {
    created: Instant,
    allocated: usize,
    budget: FrameBudget,
    frame_id: u32,
    is_keyframe: bool,
    packet_count: usize,
    overflow_logged: bool,
    slab: Vec<u8>,
    entries: Vec<PacketEntry>,
}

/// Кольцевой буфер отправленных пакетов на серверной стороне.
///
/// Хранит последние `MAX_FRAMES_BUFFERED` кадров.
/// При получении NACK ищет нужный пакет и возвращает его для повторной отправки.
pub struct NackBuffer {
    /// Кольцевая очередь переиспользуемых слотов кадров
    frames: VecDeque<NackFrameSlot>,
    max_frames: usize,
    allocated: usize,
}

impl NackBuffer {
    pub fn new() -> Self {
        Self::with_capacity(MAX_FRAMES_BUFFERED)
    }
    pub fn with_capacity(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(max_frames),
            max_frames,
            allocated: 0,
        }
    }
    pub fn clear(&mut self) {
        self.frames.clear();
        self.allocated = 0;
    }
    pub(crate) fn discard(&mut self, frame_id: u32) {
        if let Some(idx) = self
            .frames
            .iter()
            .rposition(|slot| slot.frame_id == frame_id)
        {
            if let Some(slot) = self.frames.remove(idx) {
                self.allocated -= slot.allocated;
            }
        }
    }
    fn remove_oldest(&mut self) {
        if let Some(old) = self.frames.pop_front() {
            self.allocated -= old.allocated;
        }
    }
    pub(crate) fn budget(&mut self, frame_id: u32, now: Instant) -> Option<&mut FrameBudget> {
        self.budget_with_kind(frame_id, now)
            .map(|(budget, _)| budget)
    }
    pub(crate) fn budget_with_kind(
        &mut self,
        frame_id: u32,
        now: Instant,
    ) -> Option<(&mut FrameBudget, bool)> {
        self.prune(now);
        self.frames
            .iter_mut()
            .rev()
            .find(|f| f.frame_id == frame_id)
            .map(|f| (&mut f.budget, f.is_keyframe))
    }
    fn prune(&mut self, now: Instant) {
        while self
            .frames
            .front()
            .is_some_and(|f| now.saturating_duration_since(f.created) >= HISTORY_TTL)
        {
            self.remove_oldest();
        }
    }
    pub fn begin_frame(&mut self, frame_id: u32) {
        self.begin_frame_at(frame_id, Instant::now());
    }

    pub fn begin_frame_at(&mut self, frame_id: u32, now: Instant) {
        self.prune(now);
        if self.max_frames == 0 {
            return;
        }
        if self.frames.len() >= self.max_frames {
            if let Some(mut recycled) = self.frames.pop_front() {
                recycled.frame_id = frame_id;
                recycled.created = now;
                recycled.budget.clear();
                recycled.is_keyframe = false;
                recycled.packet_count = 0;
                recycled.overflow_logged = false;
                recycled.slab.clear();
                self.frames.push_back(recycled);
                return;
            }
        }
        self.frames.push_back(NackFrameSlot {
            frame_id,
            created: now,
            allocated: 0,
            budget: FrameBudget::default(),
            is_keyframe: false,
            packet_count: 0,
            overflow_logged: false,
            slab: Vec::new(),
            entries: Vec::with_capacity(32),
        });
    }

    /// Записать срез датаграммы в единый slab буфера кадра, помечая копию флагом RETRANSMIT
    pub fn buffer_packet_slice(&mut self, frame_id: u32, packet_index: u16, datagram: &[u8]) {
        if datagram.len() > MAX_DATAGRAM {
            return;
        }
        let Some(slot) = self
            .frames
            .iter_mut()
            .rev()
            .find(|slot| slot.frame_id == frame_id)
        else {
            return;
        };

        if slot.packet_count >= MAX_PACKETS_PER_FRAME
            || (packet_index as usize) >= MAX_PACKETS_PER_FRAME
        {
            if !slot.overflow_logged {
                slot.overflow_logged = true;
                tracing::warn!(
                    "[NACK] Кадр #{} превысил лимит {} пакетов (packet_index={}), хвост не сохраняется в NackBuffer",
                    frame_id,
                    MAX_PACKETS_PER_FRAME,
                    packet_index
                );
            }
            return;
        }

        let offset = slot.slab.len();
        let needed = offset + datagram.len();
        if needed > slot.slab.capacity() {
            let previous = slot.slab.capacity();
            let target = if previous < 256 * 1024 {
                previous.saturating_mul(2).max(needed).max(1440)
            } else {
                needed.max(previous.saturating_add(256 * 1024))
            };
            slot.slab.reserve_exact(target - offset);
            let growth = slot.slab.capacity() - previous;
            self.allocated += growth;
            slot.allocated += growth;
        }
        slot.slab.extend_from_slice(datagram);

        if datagram.len() >= core_protocol::DatagramHeader::SIZE {
            let hdr: &mut core_protocol::DatagramHeader = bytemuck::from_bytes_mut(
                &mut slot.slab[offset..offset + core_protocol::DatagramHeader::SIZE],
            );
            if hdr.get_magic() == core_protocol::PROTOCOL_MAGIC {
                slot.is_keyframe |= hdr.is_keyframe();
                hdr.flags |= core_protocol::flags::RETRANSMIT;
            }
        }

        let entry = PacketEntry {
            packet_index,
            offset,
            len: datagram.len(),
        };
        if slot.packet_count == slot.entries.len() {
            slot.entries.push(entry);
        } else {
            slot.entries[slot.packet_count] = entry;
        }

        slot.packet_count += 1;
        while self.allocated > HISTORY_BYTES {
            self.remove_oldest();
        }
    }

    /// Добавить отправленный пакет в буфер текущего кадра, сразу помечая его копию флагом RETRANSMIT
    pub fn buffer_packet(&mut self, frame_id: u32, packet_index: u16, datagram: Vec<u8>) {
        self.buffer_packet_slice(frame_id, packet_index, &datagram);
    }

    /// Найти пакеты по NACK-запросу.
    ///
    /// Возвращает список датаграмм готовых к повторной отправке.
    pub fn get_packets_for_nack(&self, frame_id: u32, missing_indices: &[u16]) -> Vec<Vec<u8>> {
        self.packets_at(frame_id, missing_indices, Instant::now())
    }

    pub fn packets_at(&self, frame_id: u32, indices: &[u16], now: Instant) -> Vec<Vec<u8>> {
        let mut result = Vec::new();
        self.visit_at(frame_id, indices, now, |packet| {
            result.push(packet.to_vec())
        });
        result
    }

    /// Вызвать замыкание для каждого найденного по NACK пакета без промежуточных аллокаций (O(1) прямой индекс)
    pub fn for_each_packet_for_nack<F>(&self, frame_id: u32, missing_indices: &[u16], f: F) -> usize
    where
        F: FnMut(&[u8]),
    {
        self.visit_at(frame_id, missing_indices, Instant::now(), f)
    }

    pub(crate) fn visit_at(
        &self,
        frame_id: u32,
        missing_indices: &[u16],
        now: Instant,
        mut f: impl FnMut(&[u8]),
    ) -> usize {
        self.visit_indexed_at(frame_id, missing_indices, now, |_, pkt| f(pkt))
    }

    pub(crate) fn visit_indexed_at(
        &self,
        frame_id: u32,
        missing_indices: &[u16],
        now: Instant,
        mut f: impl FnMut(u16, &[u8]),
    ) -> usize {
        let mut sent = 0usize;
        if let Some(slot) = self.frames.iter().rev().find(|slot| {
            slot.frame_id == frame_id && now.saturating_duration_since(slot.created) < HISTORY_TTL
        }) {
            let active = &slot.entries[..slot.packet_count];
            for &idx in missing_indices {
                if let Some(entry) = active.get(idx as usize).filter(|e| e.packet_index == idx) {
                    f(idx, &slot.slab[entry.offset..entry.offset + entry.len]);
                    sent += 1;
                }
            }
        }
        sent
    }

    /// Количество кадров в буфере
    pub fn frame_count(&self) -> usize {
        let now = Instant::now();
        self.frames
            .iter()
            .filter(|f| now.saturating_duration_since(f.created) < HISTORY_TTL)
            .count()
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
    fn history_expires_and_recycling_resets_frame_budgets() {
        let now = Instant::now();
        let mut b = NackBuffer::with_capacity(1);
        b.begin_frame_at(u32::MAX, now);
        b.buffer_packet_slice(u32::MAX, 0, &[1]);
        b.budget(u32::MAX, now).unwrap().sent = 64;
        b.begin_frame_at(0, now);
        assert!(b.budget(u32::MAX, now).is_none());
        assert_eq!(b.budget(0, now).unwrap().sent, 0);
        b.buffer_packet_slice(0, 0, &[2]);
        assert_eq!(b.packets_at(0, &[0], now), vec![vec![2]]);
        assert!(b.packets_at(0, &[0], now + HISTORY_TTL).is_empty());
        assert!(b.budget(0, now + HISTORY_TTL).is_none());
        assert_eq!(b.allocated, 0);
    }

    #[test]
    fn history_bounds_retained_datagram_capacity() {
        let mut b = NackBuffer::new();
        let now = Instant::now();
        for id in 0..4 {
            b.begin_frame_at(id, now);
            for idx in 0..MAX_PACKETS_PER_FRAME {
                b.buffer_packet_slice(id, idx as u16, &[1; 1200]);
            }
            assert!(b.allocated <= HISTORY_BYTES);
        }
        assert!(b.packets_at(0, &[0], now).is_empty());
        assert_eq!(b.packets_at(3, &[2047], now).len(), 1);
        b.clear();
        assert_eq!(b.allocated, 0);
        assert!(b.packets_at(3, &[2047], now).is_empty());
    }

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

    #[test]
    fn test_nack_buffer_recycles_slot_capacity() {
        let mut buffer = NackBuffer::with_capacity(2);

        buffer.begin_frame(1);
        for idx in 0..5u16 {
            buffer.buffer_packet_slice(1, idx, &[idx as u8; 8]);
        }

        buffer.begin_frame(2);
        buffer.buffer_packet_slice(2, 0, &[99u8; 8]);

        // Вытесняем кадр 1 (с 5 пакетами) и записываем кадр 3 только с 2 пакетами
        buffer.begin_frame(3);
        buffer.buffer_packet_slice(3, 0, &[10u8; 8]);
        buffer.buffer_packet_slice(3, 1, &[20u8; 8]);

        assert!(buffer.get_packets_for_nack(1, &[0]).is_empty());
        // Индексы 2..5 от старого кадра 1 не должны быть видны в кадре 3
        let found = buffer.get_packets_for_nack(3, &[0, 1, 2, 3, 4]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], vec![10u8; 8]);
        assert_eq!(found[1], vec![20u8; 8]);
        // Слот сохранил выделенные буферы slab и метаданных на 5 пакетов
        assert_eq!(buffer.frames.back().unwrap().entries.len(), 5);
        assert!(buffer.frames.back().unwrap().slab.capacity() >= 40);
    }

    #[test]
    fn frame_budget_tracks_cooldown_per_index_and_rolls_back_unsent() {
        let now = Instant::now();
        let cooldown = Duration::from_millis(4);
        let mut buffer = NackBuffer::new();
        buffer.begin_frame_at(9, now);
        let header = core_protocol::DatagramHeader::new(
            1,
            core_protocol::ChannelId::Video,
            core_protocol::flags::KEYFRAME,
            9,
            0,
            1,
            100,
            2,
        );
        let mut pkt = Vec::from(header.as_bytes());
        pkt.extend_from_slice(&[7, 8]);
        buffer.buffer_packet_slice(9, 0, &pkt);

        let (budget, is_keyframe) = buffer.budget_with_kind(9, now).unwrap();
        assert!(is_keyframe);
        let prev0 = budget.last_for(0);
        budget.mark_sent(0, now);
        budget.sent += 1;
        assert!(budget.in_cooldown(0, now + Duration::from_millis(2), cooldown));
        assert!(!budget.in_cooldown(1, now + Duration::from_millis(2), cooldown));
        assert!(!budget.in_cooldown(0, now + cooldown, cooldown));

        budget.rollback_unsent(&[(0, prev0)]);
        assert_eq!(budget.sent, 0);
        assert!(!budget.in_cooldown(0, now, cooldown));
    }

    #[test]
    fn test_nack_buffer_protects_tail_up_to_2048_packets() {
        assert_eq!(MAX_PACKETS_PER_FRAME, core_protocol::MAX_PACKETS_PER_FRAME);
        let mut buffer = NackBuffer::new();
        buffer.begin_frame(1);

        for idx in 0..1500u16 {
            buffer.buffer_packet_slice(1, idx, &idx.to_be_bytes());
        }
        // Oversize index beyond 2048 is cleanly rejected without panicking
        buffer.buffer_packet_slice(1, MAX_PACKETS_PER_FRAME as u16, &[0xFF, 0xFF]);

        let found = buffer.get_packets_for_nack(1, &[0, 511, 512, 1024, 1499]);
        assert_eq!(found.len(), 5);
        assert_eq!(found[2], 512u16.to_be_bytes());
        assert_eq!(found[4], 1499u16.to_be_bytes());
    }

    #[test]
    fn test_for_each_packet_for_nack_direct_lookup_ignores_invalid_indices() {
        let mut buffer = NackBuffer::new();
        buffer.begin_frame(5);
        buffer.buffer_packet_slice(5, 0, &[10]);
        buffer.buffer_packet_slice(5, 1, &[20]);
        buffer.buffer_packet_slice(5, 2, &[30]);

        let mut collected = Vec::new();
        let count = buffer.for_each_packet_for_nack(5, &[0, 9999, 2, 2048], |pkt| {
            collected.push(pkt[0]);
        });
        assert_eq!(count, 2);
        assert_eq!(collected, vec![10, 30]);
    }
}
