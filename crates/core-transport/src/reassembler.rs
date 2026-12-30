use core_protocol::{ChannelId, DatagramHeader, PacketError};
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct ReassembledFrame {
    pub session_id: u64,
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
    pub repaired: bool,
    pub data: Vec<u8>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct RepairStats {
    pub skipped: u32,
    pub late: u32,
    pub requests: u32,
    pub unique: u32,
    pub retries: u32,
    pub assembled: u32,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LossBreakdown {
    pub expired_missing: u64,
    pub expired_expected: u64,
    pub superseded_missing: u64,
    pub superseded_expected: u64,
    pub evicted_missing: u64,
    pub evicted_expected: u64,
    pub repaired: u64,
}

#[derive(Clone, Copy)]
enum RetireReason {
    Expired,
    Superseded,
    Evicted,
}

struct PartialFrame {
    session_id: u64,
    total_packets: u16,
    received_packets: u16,
    min_packet_idx_seen: u16,
    max_packet_idx_seen: u16,
    timestamp_us: u64,
    is_keyframe: bool,
    created_at: Instant,
    last_activity_at: Instant,
    last_requested_at: Option<Instant>,
    insertion_seq: u64,
    requested: Vec<(u16, Instant)>,
    requested_total: usize,
    skipped: bool,
    repaired: bool,
    chunks: Vec<Option<Vec<u8>>>,
}

/// Сравнивает порядковые номера кадров с корректной обработкой переполнения u32
#[inline]
pub fn is_newer_frame(new_id: u32, old_id: u32) -> bool {
    (new_id.wrapping_sub(old_id) as i32) > 0
}

/// Высокопроизводительный сборщик фрагментированных видеокадров с жесткими лимитами памяти
pub struct FrameReassembler {
    // Count each observed frame only when complete or retired. Entirely absent
    // frames have no fragment count in v1 and cannot contribute to this ratio.
    expected_fragments: u64,
    missing_fragments: u64,
    retransmitted_fragments: u64,
    expired_expected_fragments: u64,
    expired_missing_fragments: u64,
    superseded_expected_fragments: u64,
    superseded_missing_fragments: u64,
    evicted_expected_fragments: u64,
    evicted_missing_fragments: u64,
    /// Очередь неполных кадров, строго отсортированная по frame_id
    pending_frames: BTreeMap<u32, PartialFrame>,
    max_frame_age: Duration,
    repair_stats: RepairStats,
    delivered: Option<u32>,
    completed: [Option<u32>; 32],
    completed_cursor: usize,
    latest_completed_frame_id: u32,
    last_completed_at: Option<Instant>,
    last_valid_packet_at: Option<Instant>,
    has_completed_any: bool,
    last_cleanup: Instant,
    max_pending_frames: usize,
    expected_session_id: Option<u64>,
    next_insertion_seq: u64,
    chunk_pool: Vec<Vec<u8>>,
    slot_vec_pool: Vec<Vec<Option<Vec<u8>>>>,
    frame_data_pool: Vec<Vec<u8>>,
    evict_ids: Vec<u32>,
    nack_scratch: Vec<u16>,
}

impl FrameReassembler {
    /// Максимальное количество пакетов на кадр, согласованное с `core_protocol::MAX_PACKETS_PER_FRAME`
    pub const MAX_PACKETS_PER_FRAME: u16 = core_protocol::MAX_PACKETS_PER_FRAME as u16;
    /// Максимально допустимый скачок `frame_id` вперед относительно последнего завершенного кадра для P-кадров
    pub const MAX_FRAME_ID_JUMP: u32 = 1024;
    /// Максимальное допустимое отставание задержанного кадра относительно последнего завершенного
    const MAX_REORDER_LAG: u32 = 16;
    /// Минимальный разрыв между пропущенным индексом и старшим принятым фрагментом для раннего NACK внутри кадра
    const IN_FLIGHT_REORDER_GAP: u16 = 4;
    /// Hard upper bound on a single UDP fragment payload to prevent jumbo-datagram memory amplification.
    pub const MAX_FRAGMENT_PAYLOAD_SIZE: usize = 2048;
    const MAX_CHUNK_POOL_SIZE: usize = 512;
    /// Верхний порог емкости чанка для возврата в пул (более крупные буферы освобождаются)
    const MAX_RECYCLED_CHUNK_CAPACITY: usize = Self::MAX_FRAGMENT_PAYLOAD_SIZE;
    const MAX_SLOT_VEC_POOL_SIZE: usize = 16;
    const MAX_RECYCLED_SLOT_CAPACITY: usize = core_protocol::MAX_PACKETS_PER_FRAME;
    const MAX_FRAME_DATA_POOL_SIZE: usize = 4;
    const MAX_RECYCLED_FRAME_DATA_CAPACITY: usize = 1024 * 1024;

    pub fn new(max_frame_age: Duration) -> Self {
        let max_pending_frames = 8; // Не более 8 неполных кадров одновременно
        Self {
            pending_frames: BTreeMap::new(),
            expected_fragments: 0,
            missing_fragments: 0,
            retransmitted_fragments: 0,
            expired_expected_fragments: 0,
            expired_missing_fragments: 0,
            superseded_expected_fragments: 0,
            superseded_missing_fragments: 0,
            evicted_expected_fragments: 0,
            evicted_missing_fragments: 0,
            max_frame_age,
            repair_stats: RepairStats::default(),
            delivered: None,
            completed: [None; 32],
            completed_cursor: 0,
            latest_completed_frame_id: 0,
            last_completed_at: None,
            last_valid_packet_at: None,
            has_completed_any: false,
            last_cleanup: Instant::now(),
            max_pending_frames,
            expected_session_id: None,
            next_insertion_seq: 0,
            chunk_pool: Vec::with_capacity(Self::MAX_CHUNK_POOL_SIZE),
            slot_vec_pool: Vec::with_capacity(Self::MAX_SLOT_VEC_POOL_SIZE),
            frame_data_pool: Vec::with_capacity(Self::MAX_FRAME_DATA_POOL_SIZE),
            evict_ids: Vec::with_capacity(max_pending_frames),
            nack_scratch: Vec::with_capacity(32),
        }
    }

    fn alloc_chunk_from_pool(chunk_pool: &mut Vec<Vec<u8>>, payload: &[u8]) -> Vec<u8> {
        if payload.len() > Self::MAX_RECYCLED_CHUNK_CAPACITY {
            let mut buf = Vec::with_capacity(payload.len());
            buf.extend_from_slice(payload);
            return buf;
        }
        let mut buf = chunk_pool.pop().unwrap_or_else(|| Vec::with_capacity(1400));
        buf.clear();
        buf.extend_from_slice(payload);
        buf
    }

    fn recycle_chunk_to_pool(chunk_pool: &mut Vec<Vec<u8>>, mut chunk: Vec<u8>) {
        if chunk.capacity() <= Self::MAX_RECYCLED_CHUNK_CAPACITY
            && chunk_pool.len() < Self::MAX_CHUNK_POOL_SIZE
        {
            chunk.clear();
            chunk_pool.push(chunk);
        }
    }

    fn alloc_slot_vec_from_pool(
        slot_vec_pool: &mut Vec<Vec<Option<Vec<u8>>>>,
        total_packets: usize,
    ) -> Vec<Option<Vec<u8>>> {
        let mut slots = if let Some(idx) = slot_vec_pool
            .iter()
            .position(|v| v.capacity() >= total_packets)
        {
            slot_vec_pool.swap_remove(idx)
        } else {
            slot_vec_pool
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(total_packets))
        };
        slots.clear();
        if slots.capacity() < total_packets {
            slots.reserve_exact(total_packets);
        }
        slots.resize_with(total_packets, || None);
        slots
    }

    fn recycle_slot_vec_to_pool(
        chunk_pool: &mut Vec<Vec<u8>>,
        slot_vec_pool: &mut Vec<Vec<Option<Vec<u8>>>>,
        mut slots: Vec<Option<Vec<u8>>>,
    ) {
        for slot in slots.iter_mut() {
            if let Some(chunk) = slot.take() {
                Self::recycle_chunk_to_pool(chunk_pool, chunk);
            }
        }
        slots.clear();
        if slots.capacity() <= Self::MAX_RECYCLED_SLOT_CAPACITY
            && slot_vec_pool.len() < Self::MAX_SLOT_VEC_POOL_SIZE
        {
            slot_vec_pool.push(slots);
        }
    }

    fn recycle_frame_chunks(&mut self, frame: PartialFrame) {
        Self::recycle_slot_vec_to_pool(&mut self.chunk_pool, &mut self.slot_vec_pool, frame.chunks);
    }

    /// Вернуть буфер данных завершенного кадра обратно в пул для повторного использования
    pub fn recycle_frame_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() <= Self::MAX_RECYCLED_FRAME_DATA_CAPACITY
            && self.frame_data_pool.len() < Self::MAX_FRAME_DATA_POOL_SIZE
        {
            buf.clear();
            self.frame_data_pool.push(buf);
        }
    }

    fn is_finished(&self, frame_id: u32) -> bool {
        self.completed.contains(&Some(frame_id))
    }

    fn record_finished(&mut self, frame_id: u32) {
        if !self.is_finished(frame_id) {
            self.completed[self.completed_cursor] = Some(frame_id);
            self.completed_cursor = (self.completed_cursor + 1) % self.completed.len();
        }
    }

    /// Привязка сборщика к конкретному идентификатору сессии
    pub fn set_expected_session_id(&mut self, session_id: Option<u64>) {
        self.expected_fragments = 0;
        self.missing_fragments = 0;
        self.retransmitted_fragments = 0;
        self.expired_expected_fragments = 0;
        self.expired_missing_fragments = 0;
        self.superseded_expected_fragments = 0;
        self.superseded_missing_fragments = 0;
        self.evicted_expected_fragments = 0;
        self.evicted_missing_fragments = 0;
        self.repair_stats = RepairStats::default();
        self.expected_session_id = session_id;
        let old_frames = std::mem::take(&mut self.pending_frames);
        for (_, frame) in old_frames {
            self.recycle_frame_chunks(frame);
        }
        self.evict_ids.clear();
        self.delivered = None;
        self.completed.fill(None);
        self.completed_cursor = 0;
        self.has_completed_any = false;
        self.last_completed_at = None;
        self.last_valid_packet_at = None;
    }

    /// Обработка входящего сырого пакета датаграммы
    pub fn process_packet(
        &mut self,
        packet_bytes: &[u8],
    ) -> Result<Option<ReassembledFrame>, PacketError> {
        self.process_packet_at(packet_bytes, Instant::now())
    }

    pub fn process_packet_at(
        &mut self,
        packet_bytes: &[u8],
        now: Instant,
    ) -> Result<Option<ReassembledFrame>, PacketError> {
        let mut frame = ReassembledFrame::default();
        if self.process_packet_core(packet_bytes, &mut frame, true, now)? {
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }

    /// Обработка входящего пакета с записью завершенного кадра в переиспользуемый `out_frame` (Zero-Allocation)
    pub fn process_packet_into(
        &mut self,
        packet_bytes: &[u8],
        out_frame: &mut ReassembledFrame,
    ) -> Result<bool, PacketError> {
        self.process_packet_core(packet_bytes, out_frame, false, Instant::now())
    }

    pub fn take_repair_stats(&mut self) -> RepairStats {
        std::mem::take(&mut self.repair_stats)
    }

    pub fn reset_chain(&mut self, through: Option<u32>) {
        for (id, frame) in std::mem::take(&mut self.pending_frames) {
            self.record_finished(id);
            self.recycle_frame_chunks(frame);
        }
        if let Some(last) = through {
            self.delivered_through(last);
        }
    }

    fn retire_incomplete(&mut self, id: u32, frame: PartialFrame, reason: RetireReason) {
        self.record_finished(id);
        let expected = u64::from(frame.total_packets);
        let missing = u64::from(frame.total_packets - frame.received_packets);
        self.expected_fragments += expected;
        self.missing_fragments += missing;
        match reason {
            RetireReason::Expired => {
                self.expired_expected_fragments += expected;
                self.expired_missing_fragments += missing;
            }
            RetireReason::Superseded => {
                self.superseded_expected_fragments += expected;
                self.superseded_missing_fragments += missing;
            }
            RetireReason::Evicted => {
                self.evicted_expected_fragments += expected;
                self.evicted_missing_fragments += missing;
            }
        }
        self.recycle_frame_chunks(frame);
    }

    /// Missing and expected fragments of retired frames after selective repair.
    pub fn take_fragment_counts(&mut self) -> (u64, u64) {
        self.cleanup_stale_frames(Instant::now());
        self.expired_expected_fragments = 0;
        self.expired_missing_fragments = 0;
        self.superseded_expected_fragments = 0;
        self.superseded_missing_fragments = 0;
        self.evicted_expected_fragments = 0;
        self.evicted_missing_fragments = 0;
        (
            std::mem::take(&mut self.missing_fragments),
            std::mem::take(&mut self.expected_fragments),
        )
    }

    /// Detailed loss counters split by retirement reason alongside repaired fragments.
    pub fn take_loss_breakdown(&mut self) -> LossBreakdown {
        self.cleanup_stale_frames(Instant::now());
        self.missing_fragments = 0;
        self.expected_fragments = 0;
        LossBreakdown {
            expired_missing: std::mem::take(&mut self.expired_missing_fragments),
            expired_expected: std::mem::take(&mut self.expired_expected_fragments),
            superseded_missing: std::mem::take(&mut self.superseded_missing_fragments),
            superseded_expected: std::mem::take(&mut self.superseded_expected_fragments),
            evicted_missing: std::mem::take(&mut self.evicted_missing_fragments),
            evicted_expected: std::mem::take(&mut self.evicted_expected_fragments),
            repaired: std::mem::take(&mut self.retransmitted_fragments),
        }
    }

    /// Number of non-duplicate fragments received via NACK retransmission since the last call.
    pub fn take_retransmitted_count(&mut self) -> u64 {
        std::mem::take(&mut self.retransmitted_fragments)
    }

    /// Combined receiver loss metrics: `(unrecovered_missing, nack_repaired, expected_fragments)`.
    pub fn take_loss_counts(&mut self) -> (u64, u64, u64) {
        let (missing, expected) = self.take_fragment_counts();
        let repaired = self.take_retransmitted_count();
        (missing, repaired, expected)
    }

    /// Проверяет, собирается ли указанный кадр сейчас в `pending_frames`.
    pub fn is_frame_pending(&self, frame_id: u32) -> bool {
        self.pending_frames.contains_key(&frame_id)
    }

    fn evict_for_capacity(&mut self, now: Instant) {
        self.cleanup_stale_frames(now);
        if self.pending_frames.len() >= self.max_pending_frames {
            // При переполнении сначала вытесняем самый старый по времени вставки P-кадр
            // (строгий полный порядок `(created_at, insertion_seq)`), сохраняя
            // восстанавливающиеся ключевые кадры.
            let oldest_id_opt = self
                .pending_frames
                .iter()
                .filter(|(_, frame)| !frame.is_keyframe)
                .min_by_key(|(_, frame)| (frame.created_at, frame.insertion_seq))
                .map(|(&id, _)| id)
                .or_else(|| {
                    self.pending_frames
                        .iter()
                        .min_by_key(|(_, frame)| (frame.created_at, frame.insertion_seq))
                        .map(|(&id, _)| id)
                });
            if let Some(oldest_id) = oldest_id_opt {
                if let Some(evicted) = self.pending_frames.remove(&oldest_id) {
                    self.retire_incomplete(oldest_id, evicted, RetireReason::Evicted);
                }
            }
        }
    }

    pub fn delivered_through(&mut self, frame_id: u32) {
        if self
            .delivered
            .is_none_or(|old| is_newer_frame(frame_id, old))
        {
            self.delivered = Some(frame_id);
        }
    }

    pub fn has_pending_keyframe(&self) -> bool {
        self.pending_frames.values().any(|f| f.is_keyframe)
    }

    pub fn set_max_frame_age(&mut self, limit: Duration) {
        self.max_frame_age = limit;
    }

    fn finalize_completed_frame(&mut self, frame_id: u32, is_keyframe: bool, now: Instant) {
        self.record_finished(frame_id);
        if is_keyframe {
            self.delivered_through(frame_id);
        }
        if !self.has_completed_any || is_newer_frame(frame_id, self.latest_completed_frame_id) {
            self.latest_completed_frame_id = frame_id;
            self.has_completed_any = true;
            self.last_completed_at = Some(now);
        }

        // Only a completed keyframe can invalidate older incomplete frames cleanly.
        // Completing a newer P-frame must NOT evict an older incomplete P-frame,
        // because the newer P-frame depends on the older reference chain and a
        // pending NACK/delayed packet may still complete it before `max_frame_age`.
        if is_keyframe {
            self.evict_ids.clear();
            for &id in self.pending_frames.keys() {
                if !is_newer_frame(id, frame_id) {
                    self.evict_ids.push(id);
                }
            }
            while let Some(id) = self.evict_ids.pop() {
                if let Some(evicted) = self.pending_frames.remove(&id) {
                    self.retire_incomplete(id, evicted, RetireReason::Superseded);
                }
            }
        }
    }

    fn process_packet_core(
        &mut self,
        packet_bytes: &[u8],
        out_frame: &mut ReassembledFrame,
        take_pooled_data: bool,
        now: Instant,
    ) -> Result<bool, PacketError> {
        let (header, payload) = DatagramHeader::parse(packet_bytes)?;

        // Отсекаем не-видео каналы сразу после разбора заголовка, не затрагивая состояние сборщика
        if header.get_channel()? != ChannelId::Video {
            return Ok(false);
        }

        let session_id = header.get_session_id();

        // Фильтрация чужих пакетов при наличии активной сессии
        if let Some(expected_sid) = self.expected_session_id {
            if session_id != expected_sid {
                return Ok(false);
            }
        }

        // Пакеты Hole Punch не содержат видеоданных
        if header.is_hole_punch() {
            return Ok(false);
        }

        let frame_id = header.get_frame_id();
        let packet_idx = header.get_packet_index() as usize;
        let total_packets = header.get_total_packets();
        let timestamp_us = header.get_timestamp_us();
        let is_keyframe = header.is_keyframe();
        let is_retransmit = header.is_retransmit();

        // Защита от поврежденных или вредоносных пакетов
        if total_packets == 0
            || total_packets > Self::MAX_PACKETS_PER_FRAME
            || packet_idx >= total_packets as usize
            || payload.is_empty()
            || payload.len() > Self::MAX_FRAGMENT_PAYLOAD_SIZE
        {
            return Ok(false);
        }

        // Периодическая очистка устаревших кадров раз в 25 мс.
        // Выполняем до проверки pending_frames, чтобы просроченный старый кадр
        // не мог «воскреснуть» при приходе запоздалого пакета.
        if now.saturating_duration_since(self.last_cleanup) >= Duration::from_millis(25) {
            self.cleanup_stale_frames(now);
            self.last_cleanup = now;
        }

        if self.pending_frames.get(&frame_id).is_some_and(|frame| {
            now.saturating_duration_since(frame.created_at) >= self.max_frame_age
        }) {
            if let Some(frame) = self.pending_frames.remove(&frame_id) {
                self.retire_incomplete(frame_id, frame, RetireReason::Expired);
            }
        }

        if self.has_completed_any
            && self.last_valid_packet_at.is_some_and(|last| {
                now.saturating_duration_since(last) >= self.max_frame_age.saturating_mul(4)
            })
        {
            self.cleanup_stale_frames(now);
            self.has_completed_any = false;
            self.last_completed_at = None;
            self.last_valid_packet_at = None;
        }
        let pending_len = self.pending_frames.len();

        let completed_partial = match self.pending_frames.entry(frame_id) {
            Entry::Occupied(mut occupied) => {
                let partial = occupied.get_mut();

                // Проверяем согласованность метаданных фрагмента с уже собираемым кадром
                if partial.total_packets != total_packets
                    || partial.session_id != session_id
                    || partial.is_keyframe != is_keyframe
                    || partial.timestamp_us != timestamp_us
                {
                    return Ok(false);
                }

                partial.min_packet_idx_seen = partial.min_packet_idx_seen.min(packet_idx as u16);
                partial.max_packet_idx_seen = partial.max_packet_idx_seen.max(packet_idx as u16);

                // Проверяем, не был ли этот фрагмент уже получен (дедупликация)
                if packet_idx >= partial.chunks.len() || partial.chunks[packet_idx].is_some() {
                    return Ok(false);
                }

                let chunk_buf = Self::alloc_chunk_from_pool(&mut self.chunk_pool, payload);
                partial.chunks[packet_idx] = Some(chunk_buf);
                partial.received_packets += 1;
                partial.last_activity_at = now;
                self.last_valid_packet_at = Some(now);
                if is_retransmit {
                    partial.repaired = true;
                    self.retransmitted_fragments += 1;
                }

                if partial.received_packets == partial.total_packets {
                    Some(occupied.remove())
                } else {
                    None
                }
            }
            Entry::Vacant(vacant) => {
                if is_retransmit {
                    self.repair_stats.late += 1;
                    return Ok(false);
                }
                if self.completed.contains(&Some(frame_id))
                    || self
                        .delivered
                        .is_some_and(|last| !is_newer_frame(frame_id, last))
                {
                    return Ok(false);
                }
                // Reject stale older frames and excessive P-frame jumps while ensuring:
                // 1) Delayed frames newer than `delivered` (or when no keyframe was delivered yet)
                //    within MAX_REORDER_LAG are still accepted;
                // 2) IDR keyframes always bypass MAX_FRAME_ID_JUMP so large gaps recover immediately.
                if self.has_completed_any {
                    if !is_newer_frame(frame_id, self.latest_completed_frame_id) {
                        if self.latest_completed_frame_id.wrapping_sub(frame_id)
                            >= Self::MAX_REORDER_LAG
                        {
                            return Ok(false);
                        }
                    } else if !is_keyframe
                        && frame_id.wrapping_sub(self.latest_completed_frame_id)
                            > Self::MAX_FRAME_ID_JUMP
                    {
                        return Ok(false);
                    }
                }

                self.last_valid_packet_at = Some(now);

                // Быстрый путь для однопакетного кадра без вставки в BTreeMap и пулы
                if total_packets == 1 {
                    out_frame.session_id = session_id;
                    out_frame.frame_id = frame_id;
                    out_frame.timestamp_us = timestamp_us;
                    out_frame.is_keyframe = is_keyframe;
                    out_frame.repaired = false;
                    if take_pooled_data {
                        if let Some(pooled) = self.frame_data_pool.pop() {
                            out_frame.data = pooled;
                        }
                    }
                    out_frame.data.clear();
                    if out_frame.data.capacity() < payload.len() {
                        out_frame.data.reserve(payload.len());
                    }
                    out_frame.data.extend_from_slice(payload);

                    self.expected_fragments += u64::from(total_packets);
                    self.finalize_completed_frame(frame_id, is_keyframe, now);
                    return Ok(true);
                }

                let seq = self.next_insertion_seq;
                self.next_insertion_seq = self.next_insertion_seq.wrapping_add(1);

                if pending_len < self.max_pending_frames {
                    let mut chunks = Self::alloc_slot_vec_from_pool(
                        &mut self.slot_vec_pool,
                        total_packets as usize,
                    );
                    let chunk_buf = Self::alloc_chunk_from_pool(&mut self.chunk_pool, payload);
                    chunks[packet_idx] = Some(chunk_buf);

                    vacant.insert(PartialFrame {
                        session_id,
                        total_packets,
                        received_packets: 1,
                        min_packet_idx_seen: packet_idx as u16,
                        max_packet_idx_seen: packet_idx as u16,
                        timestamp_us,
                        is_keyframe,
                        created_at: now,
                        last_activity_at: now,
                        last_requested_at: None,
                        requested: Vec::new(),
                        requested_total: 0,
                        skipped: false,
                        repaired: false,
                        insertion_seq: seq,
                        chunks,
                    });
                    return Ok(false);
                } else {
                    self.evict_for_capacity(now);

                    let mut chunks = Self::alloc_slot_vec_from_pool(
                        &mut self.slot_vec_pool,
                        total_packets as usize,
                    );
                    let chunk_buf = Self::alloc_chunk_from_pool(&mut self.chunk_pool, payload);
                    chunks[packet_idx] = Some(chunk_buf);

                    self.pending_frames.insert(
                        frame_id,
                        PartialFrame {
                            session_id,
                            total_packets,
                            received_packets: 1,
                            min_packet_idx_seen: packet_idx as u16,
                            max_packet_idx_seen: packet_idx as u16,
                            timestamp_us,
                            is_keyframe,
                            created_at: now,
                            last_activity_at: now,
                            last_requested_at: None,
                            requested: Vec::new(),
                            requested_total: 0,
                            skipped: false,
                            repaired: false,
                            insertion_seq: seq,
                            chunks,
                        },
                    );
                    return Ok(false);
                }
            }
        };

        if let Some(mut partial) = completed_partial {
            out_frame.repaired = partial.repaired;
            if partial.repaired {
                self.repair_stats.assembled += 1;
            }
            // Все фрагменты получены — собираем целый кадр
            let total_size: usize = partial
                .chunks
                .iter()
                .map(|c| c.as_ref().map_or(0, |b| b.len()))
                .sum();

            out_frame.session_id = partial.session_id;
            out_frame.frame_id = frame_id;
            out_frame.timestamp_us = partial.timestamp_us;
            out_frame.is_keyframe = partial.is_keyframe;
            if take_pooled_data {
                if let Some(pooled) = self.frame_data_pool.pop() {
                    out_frame.data = pooled;
                }
            }
            out_frame.data.clear();
            if out_frame.data.capacity() < total_size {
                out_frame.data.reserve(total_size);
            }

            for slot in partial.chunks.iter_mut() {
                if let Some(chunk) = slot.take() {
                    out_frame.data.extend_from_slice(&chunk);
                    Self::recycle_chunk_to_pool(&mut self.chunk_pool, chunk);
                }
            }
            Self::recycle_slot_vec_to_pool(
                &mut self.chunk_pool,
                &mut self.slot_vec_pool,
                partial.chunks,
            );

            self.expected_fragments += u64::from(total_packets);
            self.finalize_completed_frame(frame_id, is_keyframe, now);
            return Ok(true);
        }

        Ok(false)
    }

    /// Получить список номеров недостающих пакетов для указанного кадра среди всех фрагментов (0..total_packets).
    /// Используется когда передача кадра завершена (пришел последний пакет) или при анализе отставшего кадра.
    pub fn get_missing_packets(&self, frame_id: u32) -> Option<Vec<u16>> {
        let partial = self.pending_frames.get(&frame_id)?;
        let missing: Vec<u16> = partial
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(idx, chunk)| {
                if chunk.is_none() {
                    Some(idx as u16)
                } else {
                    None
                }
            })
            .collect();
        if missing.is_empty() {
            None
        } else {
            Some(missing)
        }
    }

    /// Получить список пропущенных пакетов только среди уже принятого диапазона (до max_packet_idx_seen).
    /// Используется на лету во время активного приема кадра (in-flight), чтобы выявлять промежуточные дыры
    /// без генерации ложного NACK-шторма по пакетам, которые еще просто летят по сети.
    pub fn get_missing_packets_in_flight(&self, frame_id: u32) -> Option<Vec<u16>> {
        let partial = self.pending_frames.get(&frame_id)?;
        let limit =
            (partial.max_packet_idx_seen as usize).min(partial.chunks.len().saturating_sub(1));
        let missing: Vec<u16> = partial.chunks[..=limit]
            .iter()
            .enumerate()
            .filter_map(|(idx, chunk)| {
                if chunk.is_none() {
                    Some(idx as u16)
                } else {
                    None
                }
            })
            .collect();
        if missing.is_empty() {
            None
        } else {
            Some(missing)
        }
    }

    fn sorted_pending_ids(&self) -> Vec<u32> {
        let mut order: Vec<(bool, Instant, u64, u32)> = self
            .pending_frames
            .iter()
            .map(|(&id, frame)| {
                (
                    !frame.is_keyframe,
                    frame.created_at,
                    frame.insertion_seq,
                    id,
                )
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, _, _, id)| id).collect()
    }

    /// Собрать список отсутствующих пакетов для всех неполных кадров, которые либо строго старше
    /// `current_frame_id`, либо не получали новых фрагментов дольше `min_age`.
    ///
    /// Очищает `out` и добавляет `(frame_id, missing_indices)` (не более `max_indices_per_frame`
    /// индексов на кадр), что позволяет выявлять в том числе потерянные хвостовые пакеты и малые кадры.
    pub fn collect_pending_nacks(
        &self,
        min_age: Duration,
        current_frame_id: Option<u32>,
        max_indices_per_frame: usize,
        out: &mut Vec<(u32, Vec<u16>)>,
    ) {
        out.clear();
        if max_indices_per_frame == 0 {
            return;
        }

        let now = Instant::now();
        for frame_id in self.sorted_pending_ids() {
            let Some(partial) = self.pending_frames.get(&frame_id) else {
                continue;
            };
            let is_older = current_frame_id.is_some_and(|cur| is_newer_frame(cur, frame_id));
            let is_inactive = now.saturating_duration_since(partial.last_activity_at) >= min_age;
            if !is_older && !is_inactive {
                continue;
            }

            let remaining_missing =
                (partial.total_packets as usize).saturating_sub(partial.received_packets as usize);
            if remaining_missing == 0 {
                continue;
            }

            let mut missing = Vec::with_capacity(remaining_missing.min(max_indices_per_frame));
            for (idx, chunk) in partial.chunks.iter().enumerate() {
                if chunk.is_none() {
                    missing.push(idx as u16);
                    if missing.len() >= max_indices_per_frame {
                        break;
                    }
                }
            }

            if !missing.is_empty() {
                out.push((frame_id, missing));
            }
        }
    }

    /// Обойти все кадры с недостающими пакетами без выделения `Vec<u16>` на каждом вызове (использует `nack_scratch`)
    pub fn for_each_pending_nack<F>(
        &mut self,
        min_age: Duration,
        current_frame_id: Option<u32>,
        max_indices_per_frame: usize,
        mut f: F,
    ) where
        F: FnMut(u32, &[u16]),
    {
        if max_indices_per_frame == 0 {
            return;
        }

        let now = Instant::now();
        let ordered_ids = self.sorted_pending_ids();
        for frame_id in ordered_ids {
            let Some(partial) = self.pending_frames.get(&frame_id) else {
                continue;
            };
            let is_older = current_frame_id.is_some_and(|cur| is_newer_frame(cur, frame_id));
            let is_inactive = now.saturating_duration_since(partial.last_activity_at) >= min_age;
            if !is_older && !is_inactive {
                continue;
            }

            let remaining_missing =
                (partial.total_packets as usize).saturating_sub(partial.received_packets as usize);
            if remaining_missing == 0 {
                continue;
            }

            self.nack_scratch.clear();
            for (idx, chunk) in partial.chunks.iter().enumerate() {
                if chunk.is_none() {
                    self.nack_scratch.push(idx as u16);
                    if self.nack_scratch.len() >= max_indices_per_frame {
                        break;
                    }
                }
            }

            if !self.nack_scratch.is_empty() {
                f(frame_id, &self.nack_scratch);
            }
        }
    }

    pub fn schedule_nacks(
        &mut self,
        now: Instant,
        current: Option<u32>,
        rtt: Duration,
        send: impl FnMut(u32, Vec<u16>),
    ) {
        self.schedule_repairs(now, current, rtt, |_, _, _| Duration::MAX, send);
    }

    pub fn schedule_repairs(
        &mut self,
        now: Instant,
        current: Option<u32>,
        rtt: Duration,
        mut remaining: impl FnMut(u32, bool, Duration) -> Duration,
        mut send: impl FnMut(u32, Vec<u16>),
    ) -> bool {
        let mut refresh = false;
        use crate::sender::{
            DEFAULT_NACK_MAX_PACKETS_PER_FRAME as P_BUDGET,
            DEFAULT_NACK_MAX_PACKETS_PER_KEYFRAME as K_BUDGET,
            MAX_NACK_INDICES_PER_REQUEST as BATCH,
        };
        let rtt = rtt.max(Duration::from_millis(5));
        let ordered_ids = self.sorted_pending_ids();
        for id in ordered_ids {
            let Some(frame) = self.pending_frames.get_mut(&id) else {
                continue;
            };
            if frame.skipped {
                continue;
            }
            let newer = current.is_some_and(|new| is_newer_frame(new, id));
            let idle = now.saturating_duration_since(frame.last_activity_at);
            let in_flight_only = !newer && idle < Duration::from_millis(5);
            let unique_budget = if frame.is_keyframe {
                K_BUDGET
            } else {
                P_BUDGET
            };
            let total_budget = unique_budget.saturating_mul(2);
            let age = now.saturating_duration_since(frame.created_at);
            let budget =
                self.max_frame_age
                    .saturating_sub(age)
                    .min(remaining(id, frame.is_keyframe, age));
            let in_flight = frame.last_requested_at.is_some_and(|at| {
                now.saturating_duration_since(at) < rtt + Duration::from_millis(2)
            });
            let unrequested_overflow = frame.requested.len() >= unique_budget
                && frame.chunks.iter().enumerate().any(|(idx, chunk)| {
                    chunk.is_none() && !frame.requested.iter().any(|(i, _)| *i == idx as u16)
                });
            if rtt >= budget || frame.requested_total >= total_budget || unrequested_overflow {
                if age >= self.max_frame_age
                    || (!in_flight && (newer || idle >= Duration::from_millis(12)))
                {
                    frame.skipped = true;
                    self.repair_stats.skipped += 1;
                    refresh = true;
                }
                continue;
            }
            let limit = BATCH.min(total_budget.saturating_sub(frame.requested_total));
            let mut indices = Vec::new();
            let mut new_unique = 0usize;
            for retry in [false, true] {
                for (idx, chunk) in frame.chunks.iter().enumerate() {
                    if indices.len() == limit {
                        break;
                    }
                    if chunk.is_some() {
                        continue;
                    }
                    let index = idx as u16;
                    if in_flight_only
                        && !(index > frame.min_packet_idx_seen
                            && index.saturating_add(Self::IN_FLIGHT_REORDER_GAP)
                                <= frame.max_packet_idx_seen)
                    {
                        continue;
                    }
                    let previous = frame.requested.iter().find(|(i, _)| *i == index);
                    if previous.is_none() && frame.requested.len() + new_unique >= unique_budget {
                        continue;
                    }
                    if previous.is_some() == retry
                        && previous.is_none_or(|(_, at)| {
                            now.saturating_duration_since(*at) >= rtt + Duration::from_millis(2)
                        })
                    {
                        self.repair_stats.retries += u32::from(retry);
                        self.repair_stats.unique += u32::from(!retry);
                        if !retry {
                            new_unique += 1;
                        }
                        indices.push(index);
                    }
                }
            }
            if !indices.is_empty() {
                for &idx in &indices {
                    if let Some((_, at)) = frame.requested.iter_mut().find(|(i, _)| *i == idx) {
                        *at = now;
                    } else {
                        frame.requested.push((idx, now));
                    }
                }
                frame.requested_total += indices.len();
                frame.last_requested_at = Some(now);
                self.repair_stats.requests += 1;
                send(id, indices);
            }
        }
        refresh
    }

    fn cleanup_stale_frames(&mut self, now: Instant) {
        let max_age = self.max_frame_age;
        self.evict_ids.clear();
        for (&id, frame) in &self.pending_frames {
            if now.saturating_duration_since(frame.created_at) >= max_age {
                self.evict_ids.push(id);
            }
        }
        while let Some(id) = self.evict_ids.pop() {
            if let Some(evicted) = self.pending_frames.remove(&id) {
                self.retire_incomplete(id, evicted, RetireReason::Expired);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::FramePacketizer;

    #[test]
    fn nack_schedule_prioritizes_unique_repairs_within_deadline() {
        let packets = FramePacketizer::packetize_to_datagrams(7, 1, 1, true, &[1; 100], 1);
        for ms in [10, 30, 80] {
            let mut r = FrameReassembler::new(Duration::from_millis(50));
            for p in &packets[40..] {
                r.process_packet(p).unwrap();
            }
            let start = Instant::now();
            let mut requested = vec![];
            for offset in [0, 6] {
                r.schedule_nacks(
                    start + Duration::from_millis(offset),
                    Some(2),
                    Duration::from_millis(ms),
                    |_, ids| requested.extend(ids),
                );
            }
            let mut completed = false;
            for &index in &requested {
                completed |= r
                    .process_packet(&packets[index as usize])
                    .unwrap()
                    .is_some();
            }
            if ms < 50 {
                assert_eq!(requested, (0..40).collect::<Vec<u16>>());
                assert!(completed);
            } else {
                assert!(requested.is_empty() && !completed);
            }
        }
    }

    #[test]
    fn fragment_counts_ignore_duplicates_and_credit_repairs() {
        let mut r = FrameReassembler::new(Duration::from_secs(5));
        let packets = |id| FramePacketizer::packetize_to_datagrams(1, id, 1, true, &[1; 10], 4);
        let a = packets(1);
        for i in [2, 0, 0] {
            r.process_packet(&a[i]).unwrap();
        }
        assert_eq!(r.take_fragment_counts(), (0, 0));
        r.process_packet(&a[1]).unwrap();
        assert_eq!(r.take_fragment_counts(), (0, 3));
        r.process_packet(&packets(2)[0]).unwrap();
        for p in packets(5) {
            r.process_packet(&p).unwrap();
        }
        assert_eq!(r.take_fragment_counts(), (2, 6));
        assert_eq!(r.take_fragment_counts(), (0, 0));
    }

    #[test]
    fn test_reassemble_in_order() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let fake_payload = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let packets: Vec<_> =
            FramePacketizer::packetize(1234, 42, 1000, true, &fake_payload, 4).collect();

        let mut completed = None;
        for (header, chunk) in packets {
            let mut buf = vec![0u8; 1500];
            let len = FramePacketizer::write_datagram(&header, chunk, &mut buf);
            if let Some(frame) = reassembler.process_packet(&buf[..len]).unwrap() {
                completed = Some(frame);
            }
        }

        let frame = completed.expect("Кадр должен быть собран");
        assert_eq!(frame.session_id, 1234);
        assert_eq!(frame.frame_id, 42);
        assert!(frame.is_keyframe);
        assert_eq!(frame.data, fake_payload);
    }

    #[test]
    fn test_reassemble_out_of_order() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let fake_payload = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let mut packets: Vec<_> =
            FramePacketizer::packetize(1234, 100, 2000, false, &fake_payload, 4).collect();

        // Меняем порядок фрагментов на обратный
        packets.reverse();

        let mut completed = None;
        for (header, chunk) in packets {
            let mut buf = vec![0u8; 1500];
            let len = FramePacketizer::write_datagram(&header, chunk, &mut buf);
            if let Some(frame) = reassembler.process_packet(&buf[..len]).unwrap() {
                completed = Some(frame);
            }
        }

        let frame =
            completed.expect("Кадр должен быть собран несмотря на переупорядочивание фрагментов");
        assert_eq!(frame.frame_id, 100);
        assert!(!frame.is_keyframe);
        assert_eq!(frame.data, fake_payload);
    }

    #[test]
    fn test_sequence_rollover() {
        assert!(is_newer_frame(1, 0));
        assert!(is_newer_frame(0, u32::MAX));
        assert!(!is_newer_frame(u32::MAX, 0));
        assert!(!is_newer_frame(10, 15));
    }

    fn make_datagrams(
        session_id: u64,
        frame_id: u32,
        timestamp_us: u64,
        is_keyframe: bool,
        payload: &[u8],
        max_payload: usize,
    ) -> Vec<Vec<u8>> {
        FramePacketizer::packetize_to_datagrams(
            session_id,
            frame_id,
            timestamp_us,
            is_keyframe,
            payload,
            max_payload,
        )
    }

    #[test]
    fn test_keyframe_nack_completes_after_newer_pframe_completes() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0xCAFE_BABE;

        // Keyframe N=10 split into 4 packets; drop packet #1 to simulate loss awaiting NACK.
        let kf_payload: Vec<u8> = (0u8..16).collect();
        let kf_pkts = make_datagrams(session_id, 10, 1000, true, &kf_payload, 4);
        assert_eq!(kf_pkts.len(), 4);

        for (idx, pkt) in kf_pkts.iter().enumerate() {
            if idx != 1 {
                assert!(reassembler.process_packet(pkt).unwrap().is_none());
            }
        }
        assert_eq!(reassembler.get_missing_packets(10), Some(vec![1]));

        // Newer P-frame N+1=11 arrives completely before N's NACK retransmit arrives.
        let p_payload: Vec<u8> = (100u8..108).collect();
        let p_pkts = make_datagrams(session_id, 11, 2000, false, &p_payload, 4);
        assert_eq!(p_pkts.len(), 2);

        let mut p_completed = None;
        for pkt in &p_pkts {
            if let Some(f) = reassembler.process_packet(pkt).unwrap() {
                p_completed = Some(f);
            }
        }
        let p_frame = p_completed.expect("P-frame N+1 must complete");
        assert_eq!(p_frame.frame_id, 11);
        assert!(!p_frame.is_keyframe);
        assert_eq!(p_frame.data, p_payload);
        assert_eq!(reassembler.latest_completed_frame_id, 11);

        // Keyframe N=10 must remain tracked in pending_frames so its NACK can recover it.
        assert!(reassembler.pending_frames.contains_key(&10));
        assert_eq!(reassembler.get_missing_packets(10), Some(vec![1]));

        // NACK retransmit for packet #1 of keyframe N=10 arrives and completes N cleanly!
        let kf_frame = reassembler
            .process_packet(&kf_pkts[1])
            .unwrap()
            .expect("Keyframe N must complete when its NACK retransmit arrives");
        assert_eq!(kf_frame.frame_id, 10);
        assert!(kf_frame.is_keyframe);
        assert_eq!(kf_frame.data, kf_payload);
        assert!(reassembler.pending_frames.is_empty());
        assert_eq!(reassembler.latest_completed_frame_id, 11);

        // Duplicate packet of now-completed keyframe N=10 must be dropped cleanly.
        assert!(reassembler.process_packet(&kf_pkts[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());
    }

    #[test]
    fn test_newer_keyframe_evicts_older_incomplete_frames_and_recycles_chunks() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0xDEAD_BEEF;

        // Incomplete keyframe N=20 (3 of 4 packets received -> 3 chunks allocated)
        let kf1_pkts = make_datagrams(session_id, 20, 1000, true, &[0x11; 16], 4);
        for pkt in &kf1_pkts[..3] {
            assert!(reassembler.process_packet(pkt).unwrap().is_none());
        }

        // Incomplete P-frame N+1=21 (2 of 3 packets received -> 2 chunks allocated)
        let p_pkts = make_datagrams(session_id, 21, 2000, false, &[0x22; 12], 4);
        for pkt in &p_pkts[..2] {
            assert!(reassembler.process_packet(pkt).unwrap().is_none());
        }

        assert_eq!(reassembler.pending_frames.len(), 2);
        assert_eq!(reassembler.chunk_pool.len(), 0);
        assert_eq!(reassembler.get_missing_packets(20), Some(vec![3]));
        assert_eq!(reassembler.get_missing_packets(21), Some(vec![2]));

        // Newer keyframe N+2=22 (2 packets) arrives and completes.
        let kf2_payload = vec![0x33; 8];
        let kf2_pkts = make_datagrams(session_id, 22, 3000, true, &kf2_payload, 4);
        assert!(reassembler.process_packet(&kf2_pkts[0]).unwrap().is_none());
        let kf2 = reassembler
            .process_packet(&kf2_pkts[1])
            .unwrap()
            .expect("Newer keyframe N+2 must complete");
        assert_eq!(kf2.frame_id, 22);
        assert!(kf2.is_keyframe);
        assert_eq!(kf2.data, kf2_payload);

        // No zombies left in pending_frames; no further NACKs emitted for N or N+1.
        assert!(reassembler.pending_frames.is_empty());
        assert_eq!(reassembler.get_missing_packets(20), None);
        assert_eq!(reassembler.get_missing_packets(21), None);
        assert_eq!(reassembler.get_missing_packets_in_flight(20), None);
        assert_eq!(reassembler.get_missing_packets_in_flight(21), None);

        // Chunks from N (3), N+1 (2), and N+2 (2) are all recycled into chunk_pool.
        assert_eq!(reassembler.chunk_pool.len(), 7);

        // Late retransmits for evicted frames N and N+1 are ignored and do not recreate zombies.
        assert!(reassembler.process_packet(&kf1_pkts[3]).unwrap().is_none());
        assert!(reassembler.process_packet(&p_pkts[2]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());
    }

    #[test]
    fn test_duplicate_packets_for_already_completed_frames_are_dropped() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x5555;

        // Complete multi-packet keyframe 50
        let kf50_pkts = make_datagrams(session_id, 50, 1000, true, &[0xAA; 12], 4);
        let mut completed = None;
        for pkt in &kf50_pkts {
            if let Some(f) = reassembler.process_packet(pkt).unwrap() {
                completed = Some(f);
            }
        }
        assert_eq!(completed.unwrap().frame_id, 50);

        // Duplicate packets of already-completed keyframe 50 must be dropped
        for pkt in &kf50_pkts {
            assert!(reassembler.process_packet(pkt).unwrap().is_none());
        }
        assert!(reassembler.pending_frames.is_empty());

        // Complete single-packet P-frame 51
        let p51_pkts = make_datagrams(session_id, 51, 2000, false, &[0xBB; 4], 4);
        assert_eq!(p51_pkts.len(), 1);
        assert_eq!(
            reassembler
                .process_packet(&p51_pkts[0])
                .unwrap()
                .unwrap()
                .frame_id,
            51
        );

        // Duplicates of frame 51 (== latest), frame 50 (< latest), and unseen older frame 49 (< latest)
        assert!(reassembler.process_packet(&p51_pkts[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&kf50_pkts[0]).unwrap().is_none());
        let old49_pkts = make_datagrams(session_id, 49, 500, true, &[0xCC; 4], 4);
        assert!(reassembler
            .process_packet(&old49_pkts[0])
            .unwrap()
            .is_none());
        assert!(reassembler.pending_frames.is_empty());

        // Single-packet keyframe 52 completes; immediate duplicate must also be dropped
        let kf52_pkts = make_datagrams(session_id, 52, 3000, true, &[0xDD; 4], 4);
        assert_eq!(kf52_pkts.len(), 1);
        assert_eq!(
            reassembler
                .process_packet(&kf52_pkts[0])
                .unwrap()
                .unwrap()
                .frame_id,
            52
        );
        assert!(reassembler.process_packet(&kf52_pkts[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());
    }

    #[test]
    fn test_newer_pframe_preserves_older_incomplete_pframe_for_nack_recovery() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x7777;

        // Incomplete P-frame 100 (2 of 3 packets received)
        let p100_payload = [0x10u8; 12];
        let p100_pkts = make_datagrams(session_id, 100, 1000, false, &p100_payload, 4);
        assert!(reassembler.process_packet(&p100_pkts[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&p100_pkts[2]).unwrap().is_none());
        assert_eq!(reassembler.get_missing_packets(100), Some(vec![1]));

        // Newer P-frame 101 completes while P-frame 100 still awaits packet #1
        let p101_pkts = make_datagrams(session_id, 101, 2000, false, &[0x20; 8], 4);
        assert!(reassembler.process_packet(&p101_pkts[0]).unwrap().is_none());
        let f101 = reassembler
            .process_packet(&p101_pkts[1])
            .unwrap()
            .expect("P-frame 101 must complete");
        assert_eq!(f101.frame_id, 101);

        // Older incomplete P-frame 100 must remain pending so NACK can preserve the GOP chain
        assert_eq!(reassembler.get_missing_packets(100), Some(vec![1]));

        // Retransmitted packet #1 completes P-frame 100 cleanly
        let mut retransmitted = p100_pkts[1].clone();
        retransmitted[4] |= core_protocol::flags::RETRANSMIT;
        let f100 = reassembler
            .process_packet(&retransmitted)
            .unwrap()
            .expect("Older incomplete P-frame 100 must recover when its missing packet arrives");
        assert_eq!(f100.frame_id, 100);
        assert_eq!(f100.data, p100_payload);
        assert!(reassembler.pending_frames.is_empty());
        assert_eq!(reassembler.take_retransmitted_count(), 1);
    }

    #[test]
    fn test_expired_pending_keyframe_is_not_resurrected_by_late_packet() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
        let session_id = 0x8888;

        let kf_pkts = make_datagrams(session_id, 10, 1000, true, &[0x44; 12], 4);
        assert!(reassembler.process_packet(&kf_pkts[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&kf_pkts[2]).unwrap().is_none());

        // Newer P-frame 11 completes; keyframe 10 stays pending for recovery.
        let p_pkts = make_datagrams(session_id, 11, 2000, false, &[0x55; 4], 4);
        assert!(reassembler.process_packet(&p_pkts[0]).unwrap().is_some());
        assert!(reassembler.pending_frames.contains_key(&10));

        // Wait past both max_frame_age (30ms) and cleanup interval (25ms).
        std::thread::sleep(Duration::from_millis(45));

        // Late packet for expired keyframe 10 triggers cleanup first and is dropped without resurrection.
        assert!(reassembler.process_packet(&kf_pkts[1]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());
    }

    #[test]
    fn test_rollover_keyframe_nack_recovery_and_eviction() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x9999;

        // Keyframe at u32::MAX missing packet #1
        let kf_payload = vec![0xAB; 12];
        let kf_pkts = make_datagrams(session_id, u32::MAX, 1000, true, &kf_payload, 4);
        assert!(reassembler.process_packet(&kf_pkts[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&kf_pkts[2]).unwrap().is_none());

        // P-frame 0 (wrapped newer than u32::MAX) completes
        let p0_pkts = make_datagrams(session_id, 0, 2000, false, &[0xCD; 4], 4);
        assert_eq!(
            reassembler
                .process_packet(&p0_pkts[0])
                .unwrap()
                .unwrap()
                .frame_id,
            0
        );

        // Retransmit for u32::MAX completes it cleanly across rollover boundary
        let recovered = reassembler
            .process_packet(&kf_pkts[1])
            .unwrap()
            .expect("Keyframe u32::MAX must complete after P-frame 0");
        assert_eq!(recovered.frame_id, u32::MAX);
        assert_eq!(recovered.data, kf_payload);
        assert!(reassembler.pending_frames.is_empty());

        // Now test newer keyframe 2 evicting older incomplete frames u32::MAX+1 (0) and 1
        // Reset session to start fresh across rollover
        reassembler.set_expected_session_id(Some(session_id));
        let old_kf = make_datagrams(session_id, u32::MAX, 3000, true, &[0x11; 8], 4);
        let old_p = make_datagrams(session_id, 0, 4000, false, &[0x22; 8], 4);
        assert!(reassembler.process_packet(&old_kf[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&old_p[0]).unwrap().is_none());
        assert_eq!(reassembler.pending_frames.len(), 2);

        let new_kf = make_datagrams(session_id, 1, 5000, true, &[0x33; 4], 4);
        assert_eq!(
            reassembler
                .process_packet(&new_kf[0])
                .unwrap()
                .unwrap()
                .frame_id,
            1
        );
        assert!(reassembler.pending_frames.is_empty());
    }

    #[test]
    fn test_overflow_prefers_evicting_pframe_over_pending_keyframe() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0xABCD;

        // Pending keyframe 10 (missing pkt 1)
        let kf_payload = vec![0x77; 8];
        let kf_pkts = make_datagrams(session_id, 10, 1000, true, &kf_payload, 4);
        assert!(reassembler.process_packet(&kf_pkts[0]).unwrap().is_none());

        // Fill remaining 7 slots with incomplete P-frames 11..=17
        for fid in 11..=17u32 {
            let pkts = make_datagrams(session_id, fid, (fid as u64) * 1000, false, &[0x11; 8], 4);
            assert!(reassembler.process_packet(&pkts[0]).unwrap().is_none());
        }
        assert_eq!(reassembler.pending_frames.len(), 8);

        // Arriving P-frame 18 forces overflow eviction -> must evict oldest P-frame 11, NOT keyframe 10
        let p18_pkts = make_datagrams(session_id, 18, 18_000, false, &[0x22; 8], 4);
        assert!(reassembler.process_packet(&p18_pkts[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.contains_key(&10));
        assert!(!reassembler.pending_frames.contains_key(&11));

        // Keyframe 10 can still complete when its missing packet arrives
        let kf = reassembler
            .process_packet(&kf_pkts[1])
            .unwrap()
            .expect("Pending keyframe must survive P-frame overflow eviction");
        assert_eq!(kf.frame_id, 10);
        assert_eq!(kf.data, kf_payload);
    }

    #[test]
    fn test_rejects_excessive_frame_id_jump() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x1234;

        // Fresh session establishes baseline at frame 50_000
        let first = make_datagrams(session_id, 50_000, 1000, true, &[1, 2, 3, 4], 4);
        assert_eq!(
            reassembler
                .process_packet(&first[0])
                .unwrap()
                .unwrap()
                .frame_id,
            50_000
        );

        // Jump of MAX_FRAME_ID_JUMP + 1 for a P-frame must be rejected while stream is active
        let too_far = make_datagrams(
            session_id,
            50_000 + FrameReassembler::MAX_FRAME_ID_JUMP + 1,
            2000,
            false,
            &[5, 6, 7, 8],
            4,
        );
        assert!(reassembler.process_packet(&too_far[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());

        // Jump right at MAX_FRAME_ID_JUMP is accepted for P-frames
        let boundary = make_datagrams(
            session_id,
            50_000 + FrameReassembler::MAX_FRAME_ID_JUMP,
            3000,
            false,
            &[7, 8, 9, 10],
            4,
        );
        let done = reassembler
            .process_packet(&boundary[0])
            .unwrap()
            .expect("Jump at MAX_FRAME_ID_JUMP must be accepted");
        assert_eq!(done.frame_id, 50_000 + FrameReassembler::MAX_FRAME_ID_JUMP);

        // IDR keyframe must bypass MAX_FRAME_ID_JUMP and resynchronize the stream
        let huge_idr = make_datagrams(session_id, 50_000 + 500_000, 4000, true, &[9, 9], 4);
        let resynced = reassembler
            .process_packet(&huge_idr[0])
            .unwrap()
            .expect("IDR keyframe must pass through MAX_FRAME_ID_JUMP");
        assert_eq!(resynced.frame_id, 50_000 + 500_000);

        // Subsequent P-frame relative to the resynced IDR succeeds
        let next_p = make_datagrams(session_id, 50_000 + 500_001, 5000, false, &[3, 4], 4);
        assert_eq!(
            reassembler
                .process_packet(&next_p[0])
                .unwrap()
                .expect("P-frame after resynced IDR must be accepted")
                .frame_id,
            50_000 + 500_001
        );
    }

    #[test]
    fn test_silence_unblocks_frame_id_jump_and_rejects_oversized_fragment() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(10));
        let session_id = 0x2222;

        // Oversized fragment payload (> MAX_FRAGMENT_PAYLOAD_SIZE) is rejected cleanly
        let jumbo = make_datagrams(
            session_id,
            1,
            1000,
            true,
            &vec![0xAA; FrameReassembler::MAX_FRAGMENT_PAYLOAD_SIZE + 1],
            FrameReassembler::MAX_FRAGMENT_PAYLOAD_SIZE + 1,
        );
        assert!(reassembler.process_packet(&jumbo[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());

        // Establish baseline at frame 10
        let first = make_datagrams(session_id, 10, 1000, true, &[1, 2], 4);
        assert!(reassembler.process_packet(&first[0]).unwrap().is_some());

        // Wait past silence unblock threshold (4 * max_frame_age = 40ms)
        std::thread::sleep(Duration::from_millis(50));

        // Even a non-keyframe jump > MAX_FRAME_ID_JUMP is unblocked after prolonged silence
        let after_pause = make_datagrams(session_id, 10_000, 99_000, false, &[7, 8], 4);
        let done = reassembler
            .process_packet(&after_pause[0])
            .unwrap()
            .expect("Prolonged silence must prevent permanent MAX_FRAME_ID_JUMP deadlock");
        assert_eq!(done.frame_id, 10_000);
    }

    #[test]
    fn test_overflow_eviction_across_u32_rollover_order() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0xDEAD_C0DE;

        // Pending keyframe at u32::MAX - 3
        let kf_pkts = make_datagrams(session_id, u32::MAX - 3, 1000, true, &[0x11; 8], 4);
        assert!(reassembler.process_packet(&kf_pkts[0]).unwrap().is_none());

        // Fill remaining 7 slots with P-frames crossing u32::MAX rollover
        let p_ids = [u32::MAX - 2, u32::MAX - 1, u32::MAX, 0, 1, 2, 3];
        for (i, &fid) in p_ids.iter().enumerate() {
            let pkts = make_datagrams(session_id, fid, (i as u64 + 2) * 1000, false, &[0x22; 8], 4);
            assert!(reassembler.process_packet(&pkts[0]).unwrap().is_none());
        }
        assert_eq!(reassembler.pending_frames.len(), 8);

        // Arriving P-frame 4 evicts the earliest-inserted P-frame (u32::MAX - 2), keeping keyframe
        let p4 = make_datagrams(session_id, 4, 10_000, false, &[0x33; 8], 4);
        assert!(reassembler.process_packet(&p4[0]).unwrap().is_none());
        assert!(reassembler.pending_frames.contains_key(&(u32::MAX - 3)));
        assert!(!reassembler.pending_frames.contains_key(&(u32::MAX - 2)));
        assert!(reassembler.pending_frames.contains_key(&0));
        assert!(reassembler.pending_frames.contains_key(&4));
    }

    #[test]
    fn test_reassembler_accepts_up_to_2048_packets() {
        assert_eq!(
            FrameReassembler::MAX_PACKETS_PER_FRAME as usize,
            core_protocol::MAX_PACKETS_PER_FRAME
        );
        let mut reassembler = FrameReassembler::new(Duration::from_millis(200));
        let session_id = 0x4242;
        let payload = vec![0x5Eu8; 1500 * 4]; // 1500 packets (> old 1024 limit)
        let pkts = make_datagrams(session_id, 1, 1000, true, &payload, 4);
        assert_eq!(pkts.len(), 1500);

        let mut completed = None;
        for pkt in &pkts {
            if let Some(frame) = reassembler.process_packet(pkt).unwrap() {
                completed = Some(frame);
            }
        }
        let frame = completed.expect("1500-packet frame must reassemble");
        assert_eq!(frame.data, payload);
    }

    #[test]
    fn test_collect_pending_nacks_older_and_aged_tail_packets() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(200));
        let session_id = 0xBEEF;

        // Frame 10 has 5 packets, but tail packets 2, 3, 4 are lost
        let pkts = make_datagrams(session_id, 10, 1000, true, &[0xAA; 20], 4);
        assert_eq!(pkts.len(), 5);
        assert!(reassembler.process_packet(&pkts[0]).unwrap().is_none());
        assert!(reassembler.process_packet(&pkts[1]).unwrap().is_none());

        let mut out = Vec::new();
        // While frame 10 is still current and fresh, no NACK is emitted yet
        reassembler.collect_pending_nacks(Duration::from_millis(40), Some(10), 32, &mut out);
        assert!(out.is_empty());

        // When newer frame_id 11 arrives, frame 10 is strictly older -> tail packets collected immediately
        reassembler.collect_pending_nacks(Duration::from_millis(40), Some(11), 32, &mut out);
        assert_eq!(out, vec![(10, vec![2, 3, 4])]);

        // Cap per-frame indices at 2
        reassembler.collect_pending_nacks(Duration::from_millis(40), Some(11), 2, &mut out);
        assert_eq!(out, vec![(10, vec![2, 3])]);

        // After inactivity >= min_age, current_frame_id=None (timeout path) also collects tail packets
        std::thread::sleep(Duration::from_millis(12));
        reassembler.collect_pending_nacks(Duration::from_millis(5), None, 32, &mut out);
        assert_eq!(out, vec![(10, vec![2, 3, 4])]);

        // Zero-alloc scratch path matches collect_pending_nacks output
        let mut scratch_collected = Vec::new();
        reassembler.for_each_pending_nack(Duration::from_millis(5), None, 32, |fid, indices| {
            scratch_collected.push((fid, indices.to_vec()));
        });
        assert_eq!(scratch_collected, vec![(10, vec![2, 3, 4])]);
    }

    #[test]
    fn test_non_video_channel_ignored_without_state_mutation() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x1111_2222;
        reassembler.set_expected_session_id(Some(session_id));

        for channel in [ChannelId::AudioHostToClient, ChannelId::Input] {
            let hdr = DatagramHeader::new(
                session_id,
                channel,
                core_protocol::flags::LAST_PACKET_IN_FRAME,
                99,
                0,
                1,
                12345,
                4,
            );
            let mut pkt = Vec::with_capacity(DatagramHeader::SIZE + 4);
            pkt.extend_from_slice(hdr.as_bytes());
            pkt.extend_from_slice(&[1, 2, 3, 4]);

            assert!(reassembler.process_packet(&pkt).unwrap().is_none());
            assert!(reassembler.pending_frames.is_empty());
            assert!(!reassembler.has_completed_any);
            assert_eq!(reassembler.latest_completed_frame_id, 0);
        }

        // Also ensure multi-packet non-video datagram doesn't enter pending_frames
        let multi_audio = DatagramHeader::new(
            session_id,
            ChannelId::AudioHostToClient,
            0,
            100,
            0,
            2,
            20000,
            4,
        );
        let mut pkt = Vec::with_capacity(DatagramHeader::SIZE + 4);
        pkt.extend_from_slice(multi_audio.as_bytes());
        pkt.extend_from_slice(&[5, 6, 7, 8]);
        assert!(reassembler.process_packet(&pkt).unwrap().is_none());
        assert!(reassembler.pending_frames.is_empty());
        assert!(!reassembler.has_completed_any);
    }

    #[test]
    fn test_rejects_mismatched_fragment_metadata() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x5050;
        let payload = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22, 0x33];
        let pkts = make_datagrams(session_id, 50, 5000, true, &payload, 3);
        assert_eq!(pkts.len(), 3);

        // First fragment establishes frame 50 metadata
        assert!(reassembler.process_packet(&pkts[0]).unwrap().is_none());

        // Helper to build a single corrupted fragment #1 for frame 50
        let make_bad_frag1 = |sid: u64, is_kf: bool, ts: u64, total: u16| -> Vec<u8> {
            let flags = if is_kf {
                core_protocol::flags::KEYFRAME
            } else {
                0
            };
            let hdr = DatagramHeader::new(sid, ChannelId::Video, flags, 50, 1, total, ts, 3);
            let mut buf = Vec::with_capacity(DatagramHeader::SIZE + 3);
            buf.extend_from_slice(hdr.as_bytes());
            buf.extend_from_slice(&[0x99, 0x99, 0x99]);
            buf
        };

        // Mismatched session_id (when expected_session_id is None)
        assert!(reassembler
            .process_packet(&make_bad_frag1(session_id + 1, true, 5000, 3))
            .unwrap()
            .is_none());
        // Mismatched is_keyframe
        assert!(reassembler
            .process_packet(&make_bad_frag1(session_id, false, 5000, 3))
            .unwrap()
            .is_none());
        // Mismatched timestamp_us
        assert!(reassembler
            .process_packet(&make_bad_frag1(session_id, true, 5001, 3))
            .unwrap()
            .is_none());
        // Mismatched total_packets
        assert!(reassembler
            .process_packet(&make_bad_frag1(session_id, true, 5000, 4))
            .unwrap()
            .is_none());

        // Fragment #1 slot must remain empty after all rejected packets
        assert_eq!(reassembler.get_missing_packets(50), Some(vec![1, 2]));

        // Real fragments #1 and #2 complete the frame cleanly
        assert!(reassembler.process_packet(&pkts[1]).unwrap().is_none());
        let completed = reassembler
            .process_packet(&pkts[2])
            .unwrap()
            .expect("Valid fragments must complete frame");
        assert_eq!(completed.data, payload);
    }

    #[test]
    fn test_pooling_process_packet_into_and_oversized_chunk_cap() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let session_id = 0x7788;
        let mut reusable = ReassembledFrame::default();
        reusable.data.reserve(64);
        let initial_ptr = reusable.data.as_ptr();
        let initial_cap = reusable.data.capacity();

        // Multi-packet frame 1 via process_packet_into
        let payload1 = vec![0x11u8; 12];
        let pkts1 = make_datagrams(session_id, 1, 1000, true, &payload1, 4);
        for pkt in &pkts1[..pkts1.len() - 1] {
            assert!(!reassembler.process_packet_into(pkt, &mut reusable).unwrap());
        }
        assert!(reassembler
            .process_packet_into(pkts1.last().unwrap(), &mut reusable)
            .unwrap());
        assert_eq!(reusable.frame_id, 1);
        assert_eq!(reusable.data, payload1);
        assert_eq!(reusable.data.as_ptr(), initial_ptr);
        assert_eq!(reusable.data.capacity(), initial_cap);
        assert_eq!(reassembler.slot_vec_pool.len(), 1);
        let slot_pool_ptr = reassembler.slot_vec_pool[0].as_ptr();

        // Multi-packet frame 2 reuses pooled slot vec and reusable output buffer
        let payload2 = vec![0x22u8; 12];
        let pkts2 = make_datagrams(session_id, 2, 2000, false, &payload2, 4);
        for pkt in &pkts2[..pkts2.len() - 1] {
            assert!(!reassembler.process_packet_into(pkt, &mut reusable).unwrap());
        }
        // While frame 2 is pending, its slot vec came from slot_vec_pool
        assert_eq!(reassembler.slot_vec_pool.len(), 0);
        assert_eq!(
            reassembler.pending_frames.get(&2).unwrap().chunks.as_ptr(),
            slot_pool_ptr
        );
        assert!(reassembler
            .process_packet_into(pkts2.last().unwrap(), &mut reusable)
            .unwrap());
        assert_eq!(reusable.data, payload2);
        assert_eq!(reusable.data.as_ptr(), initial_ptr);
        assert_eq!(reassembler.slot_vec_pool.len(), 1);

        // Oversized chunk (> MAX_RECYCLED_CHUNK_CAPACITY = 2048) must NOT bloat chunk_pool
        reassembler.chunk_pool.clear();
        let big_payload = vec![0x5Au8; 3000 * 2];
        let big_pkts = make_datagrams(session_id, 3, 3000, false, &big_payload, 3000);
        assert_eq!(big_pkts.len(), 2);
        assert!(!reassembler
            .process_packet_into(&big_pkts[0], &mut reusable)
            .unwrap());
        assert!(!reassembler
            .process_packet_into(&big_pkts[1], &mut reusable)
            .unwrap());
        assert!(!reassembler.pending_frames.contains_key(&3));
        assert!(
            reassembler.chunk_pool.is_empty(),
            "Oversized chunks > 2048 bytes must be dropped instead of cached in chunk_pool"
        );

        // Frame data pool reuse via recycle_frame_buffer + process_packet
        let mut pooled_buf = Vec::with_capacity(128);
        let pooled_ptr = pooled_buf.as_ptr();
        pooled_buf.extend_from_slice(&[1, 2, 3]);
        reassembler.recycle_frame_buffer(pooled_buf);
        let single_pkt = make_datagrams(session_id, 4, 4000, false, &[0xAB; 16], 16);
        let out = reassembler.process_packet(&single_pkt[0]).unwrap().unwrap();
        assert_eq!(out.data, vec![0xAB; 16]);
        assert_eq!(out.data.as_ptr(), pooled_ptr);
    }

    #[test]
    fn late_repair_and_original_do_not_double_count_expired_frame() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(50));
        let packets = FramePacketizer::packetize_to_datagrams(7, u32::MAX, 1, true, &[1; 8], 4);
        let mut history = crate::NackBuffer::new();
        history.begin_frame_at(u32::MAX, start);
        for (i, packet) in packets.iter().enumerate() {
            history.buffer_packet_slice(u32::MAX, i as u16, packet);
        }
        r.process_packet_at(&packets[0], start).unwrap();
        let late = start + Duration::from_millis(50);
        let reply = history.packets_at(u32::MAX, &[1], late);
        for packet in [&reply[0], &packets[1], &packets[0]] {
            assert!(r.process_packet_at(packet, late).unwrap().is_none());
        }
        assert_eq!(r.take_loss_counts(), (1, 0, 2));
        assert_eq!(r.take_loss_counts(), (0, 0, 0));
        assert_eq!(r.take_repair_stats().late, 1);
        assert!(!r.is_frame_pending(u32::MAX));
    }

    #[test]
    fn resetting_mid_frame_does_not_inflate_loss_or_erase_real_loss() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(50));
        r.set_expected_session_id(Some(7));
        let packets = |id| FramePacketizer::packetize_to_datagrams(7, id, 1, true, &[1; 100], 1);
        let expired = FramePacketizer::packetize_to_datagrams(7, 41, 1, true, &[1; 8], 4);
        r.process_packet_at(&expired[0], start).unwrap();
        let now = start + Duration::from_millis(51);
        let interrupted = packets(42);
        r.process_packet_at(&interrupted[0], now).unwrap();
        r.reset_chain(Some(42));
        for packet in &interrupted[1..] {
            assert!(r.process_packet_at(packet, now).unwrap().is_none());
        }
        assert_eq!(r.take_loss_counts(), (1, 0, 2));
        r.process_packet_at(&packets(43)[0], now).unwrap();
        r.reset_chain(None);
        assert_eq!(r.take_loss_counts(), (0, 0, 0));
        assert!(!r.has_pending_keyframe());
    }

    #[test]
    fn reset_rejects_retired_idr_and_old_session_even_after_silence() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(50));
        r.set_expected_session_id(Some(7));
        let packets = FramePacketizer::packetize_to_datagrams(7, u32::MAX, 1, true, &[1; 8], 4);
        r.process_packet_at(&packets[0], start).unwrap();
        r.reset_chain(Some(u32::MAX));
        assert!(!r.has_pending_keyframe());
        let fresh = FramePacketizer::packetize_to_datagrams(7, 0, 2, true, &[2; 4], 4);
        assert!(r.process_packet_at(&fresh[0], start).unwrap().is_some());
        for packet in packets {
            assert!(r
                .process_packet_at(&packet, start + Duration::from_secs(1))
                .unwrap()
                .is_none());
        }
        assert!(!r.has_pending_keyframe());
        r.set_expected_session_id(Some(8));
        assert!(r.process_packet_at(&fresh[0], start).unwrap().is_none());
        assert_eq!(r.take_loss_counts(), (0, 0, 0));
    }

    #[test]
    fn expired_frame_with_delivered_anchor_is_not_resurrected_even_after_jumped_retirement() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(50));
        let k = FramePacketizer::packetize_to_datagrams(1, 10, 1, true, &[1; 4], 4);
        assert!(r.process_packet_at(&k[0], start).unwrap().is_some());

        // Frame 11 starts and expires at lag < 8 from latest (12).
        let f11 = FramePacketizer::packetize_to_datagrams(1, 11, 2, false, &[2; 8], 4);
        let f12 = FramePacketizer::packetize_to_datagrams(1, 12, 3, false, &[3; 4], 4);
        r.process_packet_at(&f11[0], start).unwrap();
        r.process_packet_at(&f12[0], start + Duration::from_millis(10))
            .unwrap();
        let expired_at = start + Duration::from_millis(55);
        assert!(r.process_packet_at(&f11[1], expired_at).unwrap().is_none());

        // A frame jumping by 32 retires later without overwriting frame 11's tombstone.
        let f43 = FramePacketizer::packetize_to_datagrams(1, 43, 4, false, &[4; 8], 4);
        r.process_packet_at(&f43[0], expired_at).unwrap();
        r.process_packet_at(&f43[1], expired_at + Duration::from_millis(60))
            .unwrap();
        assert!(r
            .process_packet_at(&f11[1], expired_at + Duration::from_millis(60))
            .unwrap()
            .is_none());
        assert!(!r.is_frame_pending(11));
        assert_eq!(r.take_loss_breakdown().expired_missing, 2);
    }

    #[test]
    fn delayed_keyframe_accepted_without_delivered_and_zero_length_rejected() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(100));

        // Zero-length payload fragment must be rejected.
        let empty_hdr = DatagramHeader::new(1, ChannelId::Video, 0, 1, 0, 1, 10, 0);
        assert!(r
            .process_packet_at(empty_hdr.as_bytes(), start)
            .unwrap()
            .is_none());
        assert!(r.pending_frames.is_empty());

        // Only a P-frame completes (delivered == None), then a delayed IDR arrives at lag 10.
        let p20 = FramePacketizer::packetize_to_datagrams(1, 20, 20, false, &[1; 4], 4);
        assert!(r.process_packet_at(&p20[0], start).unwrap().is_some());
        let kf10 = FramePacketizer::packetize_to_datagrams(1, 10, 10, true, &[2; 4], 4);
        let assembled = r
            .process_packet_at(&kf10[0], start + Duration::from_millis(5))
            .unwrap()
            .expect("delayed IDR within reorder window must be accepted when delivered is None");
        assert_eq!(assembled.frame_id, 10);
        assert!(assembled.is_keyframe);
    }

    #[test]
    fn silence_expiry_uses_last_valid_packet_and_cleans_stale_pending() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(20));
        let f1 = FramePacketizer::packetize_to_datagrams(1, 1, 1, true, &[1; 4], 4);
        assert!(r.process_packet_at(&f1[0], start).unwrap().is_some());

        // Ongoing incomplete fragments prevent silence reset relative to last completed frame.
        let f2 = FramePacketizer::packetize_to_datagrams(1, 2, 2, false, &[2; 8], 4);
        r.process_packet_at(&f2[0], start + Duration::from_millis(30))
            .unwrap();
        let f3 = FramePacketizer::packetize_to_datagrams(1, 3, 3, false, &[3; 8], 4);
        r.process_packet_at(&f3[0], start + Duration::from_millis(60))
            .unwrap();
        let far_jump = FramePacketizer::packetize_to_datagrams(
            1,
            3 + FrameReassembler::MAX_FRAME_ID_JUMP + 5,
            4,
            false,
            &[4; 4],
            4,
        );
        assert!(r
            .process_packet_at(&far_jump[0], start + Duration::from_millis(90))
            .unwrap()
            .is_none());

        // After real silence >= 4 * max_frame_age with no valid packets, stale pending frames retire and jump unblocks.
        let after_silence = start + Duration::from_millis(200);
        let resumed = r
            .process_packet_at(&far_jump[0], after_silence)
            .unwrap()
            .expect("prolonged silence must retire stale frames and unblock baseline");
        assert_eq!(
            resumed.frame_id,
            3 + FrameReassembler::MAX_FRAME_ID_JUMP + 5
        );
        assert!(r.pending_frames.is_empty());
        assert_eq!(r.take_loss_breakdown().expired_missing, 2);
    }

    #[test]
    fn loss_breakdown_separates_expired_superseded_and_evicted() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(50));

        // 1. Frame 1 expires (1 missing of 2)
        let f1 = FramePacketizer::packetize_to_datagrams(1, 1, 1, false, &[1; 8], 4);
        r.process_packet_at(&f1[0], start).unwrap();
        let t1 = start + Duration::from_millis(60);

        // 2. Frame 2 is superseded by keyframe 3 (2 missing of 3)
        let f2 = FramePacketizer::packetize_to_datagrams(1, 2, 2, false, &[2; 12], 4);
        r.process_packet_at(&f2[0], t1).unwrap();
        let kf3 = FramePacketizer::packetize_to_datagrams(1, 3, 3, true, &[3; 4], 4);
        assert!(r.process_packet_at(&kf3[0], t1).unwrap().is_some());

        // 3. Fill 8 pending P-frames (4..=11), then frame 12 evicts frame 4 (1 missing of 2)
        for fid in 4..=12u32 {
            let f = FramePacketizer::packetize_to_datagrams(1, fid, fid as u64, false, &[5; 8], 4);
            r.process_packet_at(&f[0], t1).unwrap();
        }

        let breakdown = r.take_loss_breakdown();
        assert_eq!(
            breakdown,
            LossBreakdown {
                expired_missing: 1,
                expired_expected: 2,
                superseded_missing: 2,
                superseded_expected: 3,
                evicted_missing: 1,
                evicted_expected: 2,
                repaired: 0,
            }
        );
        assert_eq!(r.take_fragment_counts(), (0, 0));
    }

    #[test]
    fn keyframe_nack_priority_and_rollover_order() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(100));
        let p0 = FramePacketizer::packetize_to_datagrams(1, 0, 2, false, &[1; 8], 4);
        let kf_max = FramePacketizer::packetize_to_datagrams(1, u32::MAX, 1, true, &[2; 8], 4);
        let p1 = FramePacketizer::packetize_to_datagrams(1, 1, 3, false, &[3; 8], 4);
        r.process_packet_at(&kf_max[0], start).unwrap();
        r.process_packet_at(&p0[0], start + Duration::from_millis(1))
            .unwrap();
        r.process_packet_at(&p1[0], start + Duration::from_millis(2))
            .unwrap();

        let mut scheduled = Vec::new();
        r.schedule_nacks(
            start + Duration::from_millis(10),
            Some(2),
            Duration::from_millis(5),
            |id, _| scheduled.push(id),
        );
        assert_eq!(scheduled, vec![u32::MAX, 0, 1]);

        let mut collected = Vec::new();
        r.collect_pending_nacks(Duration::ZERO, Some(2), 32, &mut collected);
        assert_eq!(
            collected.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            vec![u32::MAX, 0, 1]
        );
    }

    #[test]
    fn in_flight_interior_hole_triggers_early_nack_without_reverse_order_false_positive() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(100));
        let pkts = FramePacketizer::packetize_to_datagrams(1, 10, 1, true, &[9; 20], 1);

        // Reverse-order arrival alone must not fire an early in-flight NACK.
        r.process_packet_at(&pkts[19], start).unwrap();
        let mut early = Vec::new();
        r.schedule_nacks(start, Some(10), Duration::from_millis(5), |id, ids| {
            early.push((id, ids));
        });
        assert!(early.is_empty());

        // Once packet 0 and packets beyond gap 4 arrive, missing interior hole 2 fires immediately.
        r.process_packet_at(&pkts[0], start).unwrap();
        r.process_packet_at(&pkts[1], start).unwrap();
        for pkt in &pkts[3..19] {
            r.process_packet_at(pkt, start).unwrap();
        }
        r.schedule_nacks(start, Some(10), Duration::from_millis(5), |id, ids| {
            early.push((id, ids));
        });
        assert_eq!(early, vec![(10, vec![2])]);
    }

    #[test]
    fn deduplicated_nack_budget_recovers_80_packet_idr_and_survives_lost_nack_rounds() {
        let start = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(100));
        let pkts = FramePacketizer::packetize_to_datagrams(1, 5, 1, true, &[7; 100], 1);
        for pkt in &pkts[80..] {
            r.process_packet_at(pkt, start).unwrap();
        }
        let mut requested = Vec::new();
        for offset in [0, 6, 12] {
            r.schedule_nacks(
                start + Duration::from_millis(offset),
                Some(6),
                Duration::from_millis(5),
                |_, ids| requested.extend(ids),
            );
        }
        requested.sort_unstable();
        requested.dedup();
        assert_eq!(requested, (0..80).collect::<Vec<u16>>());
        let mut completed = false;
        for idx in requested {
            completed |= r
                .process_packet_at(&pkts[idx as usize], start + Duration::from_millis(15))
                .unwrap()
                .is_some();
        }
        assert!(completed);

        // Losing the first and second NACK rounds for 32 missing packets must still permit a 3rd retry.
        let mut r2 = FrameReassembler::new(Duration::from_millis(100));
        let pkts2 = FramePacketizer::packetize_to_datagrams(1, 6, 2, false, &[4; 40], 1);
        for pkt in &pkts2[32..] {
            r2.process_packet_at(pkt, start).unwrap();
        }
        let mut rounds = Vec::new();
        for offset in [0, 8, 16] {
            r2.schedule_nacks(
                start + Duration::from_millis(offset),
                Some(7),
                Duration::from_millis(5),
                |_, ids| rounds.push(ids),
            );
        }
        assert_eq!(rounds.len(), 3);
        assert_eq!(rounds[0], (0..32).collect::<Vec<u16>>());
        assert_eq!(rounds[1], (0..32).collect::<Vec<u16>>());
        assert_eq!(rounds[2], (0..32).collect::<Vec<u16>>());
        let stats = r2.take_repair_stats();
        assert_eq!((stats.unique, stats.retries, stats.skipped), (32, 64, 0));

        // P-frame losing more than its 64 unique budget skips and requests refresh once in-flight expires.
        let mut r3 = FrameReassembler::new(Duration::from_millis(100));
        let pkts3 = FramePacketizer::packetize_to_datagrams(1, 7, 3, false, &[3; 90], 1);
        for pkt in &pkts3[80..] {
            r3.process_packet_at(pkt, start).unwrap();
        }
        let refresh = r3.schedule_repairs(
            start,
            Some(8),
            Duration::from_millis(5),
            |_, _, _| Duration::MAX,
            |_, _| {},
        );
        assert!(!refresh);
        let refresh2 = r3.schedule_repairs(
            start + Duration::from_millis(6),
            Some(8),
            Duration::from_millis(5),
            |_, _, _| Duration::MAX,
            |_, _| {},
        );
        assert!(!refresh2);
        let refresh3 = r3.schedule_repairs(
            start + Duration::from_millis(14),
            Some(8),
            Duration::from_millis(5),
            |_, _, _| Duration::MAX,
            |_, _| {},
        );
        assert!(refresh3);
    }
}
