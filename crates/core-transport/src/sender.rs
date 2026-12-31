//! # PacedSender — Отправка видеопакетов с пейсингом и защитой от переполнения
//!
//! Равномерно распределяет отправку пакетов кадра по времени (pacing),
//! предотвращая взрывные всплески трафика (micro-bursts), которые переполняют
//! буферы роутеров и сетевых карт даже в гигабитной локальной сети.
//! Также сохраняет отправленные датаграммы в `NackBuffer` для возможности повторной отправки.

use parking_lot::Mutex;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::nack::NackBuffer;
use crate::pacer::{BurstSchedule, PacketPacer, BURST_TIME};

/// Максимальное число уникальных индексов пакетов в одном запросе NACK
pub const MAX_NACK_INDICES_PER_REQUEST: usize = 32;
/// Минимальный интервал между повторными NACK для одного и того же кадра
pub const DEFAULT_NACK_PER_FRAME_COOLDOWN: Duration = Duration::from_millis(4);
/// Максимальное число повторно отправляемых пакетов на один P-кадр
pub const DEFAULT_NACK_MAX_PACKETS_PER_FRAME: usize = 64;
/// Максимальное число повторно отправляемых пакетов на один ключевой кадр
pub const DEFAULT_NACK_MAX_PACKETS_PER_KEYFRAME: usize = 128;
/// Лимит скорости повторных передач NACK (пакетов в секунду)
pub const DEFAULT_NACK_RATE_PER_SEC: f64 = 1_200.0;
/// Начальная/пиковая емкость bucket-а для кратковременного всплеска NACK
pub const DEFAULT_NACK_BURST_CAPACITY: f64 = 128.0;

#[cfg(windows)]
mod waitable_timer {
    use std::cell::RefCell;
    use std::time::Duration;

    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateWaitableTimerExW(
            lp_timer_attributes: *const core::ffi::c_void,
            lp_timer_name: *const u16,
            dw_flags: u32,
            dw_desired_access: u32,
        ) -> isize;
        fn SetWaitableTimer(
            h_timer: isize,
            lp_due_time: *const i64,
            l_period: i32,
            pfn_completion_routine: *const core::ffi::c_void,
            lp_arg_to_completion_routine: *const core::ffi::c_void,
            f_resume: i32,
        ) -> i32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    struct HighResTimer {
        handle: isize,
    }

    impl HighResTimer {
        fn new() -> Option<Self> {
            // SAFETY: Передаем нулевые указатели для анонимного таймера с валидными флагами Win32 API.
            let handle = unsafe {
                CreateWaitableTimerExW(
                    core::ptr::null(),
                    core::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            if handle == 0 {
                None
            } else {
                Some(Self { handle })
            }
        }

        fn wait(&self, duration: Duration) -> bool {
            let ticks_100ns = (duration.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
            let due_time = -ticks_100ns;
            // SAFETY: `self.handle` — валидный дескриптор таймера, `due_time` — валидный указатель на локальный `i64`.
            let set_ok = unsafe {
                SetWaitableTimer(
                    self.handle,
                    &due_time,
                    0,
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                )
            };
            if set_ok == 0 {
                return false;
            }
            // SAFETY: `self.handle` — валидный взведенный дескриптор таймера.
            unsafe { WaitForSingleObject(self.handle, INFINITE) == 0 }
        }
    }

    impl Drop for HighResTimer {
        fn drop(&mut self) {
            if self.handle != 0 {
                // SAFETY: `self.handle` создан через `CreateWaitableTimerExW` и закрывается ровно один раз.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    thread_local! {
        static THREAD_TIMER: RefCell<Option<HighResTimer>> = RefCell::new(HighResTimer::new());
    }

    pub fn sleep_duration(duration: Duration) -> bool {
        THREAD_TIMER.with(|cell| {
            if let Some(timer) = cell.borrow().as_ref() {
                timer.wait(duration)
            } else {
                false
            }
        })
    }
}

/// Ожидание до абсолютного дедлайна `deadline` без длительного 100% CPU busy-spin
#[inline]
pub fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if now >= deadline {
        return;
    }

    let remaining = deadline - now;
    #[cfg(windows)]
    if remaining >= Duration::from_micros(160) {
        let wait_dur = remaining.saturating_sub(Duration::from_micros(80));
        if !wait_dur.is_zero()
            && !waitable_timer::sleep_duration(wait_dur)
            && remaining >= Duration::from_millis(2)
        {
            std::thread::sleep(remaining.saturating_sub(Duration::from_micros(1_100)));
        }
    }

    #[cfg(not(windows))]
    if remaining >= Duration::from_millis(2) {
        std::thread::sleep(remaining.saturating_sub(Duration::from_micros(1_100)));
    }

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let left = deadline - now;
        if left > Duration::from_micros(250) {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Высокоточная микросекундная пауза для пейсинга пакетов
#[inline]
pub fn accurate_sleep(duration: Duration) {
    if duration.is_zero() {
        return;
    }
    sleep_until(Instant::now() + duration);
}

/// Максимальное число повторных попыток при временном переполнении буфера сокета (`WouldBlock` / `WSAENOBUFS`)
const MAX_TRANSIENT_SEND_RETRIES: usize = 4;
const WSAENOBUFS_ERROR_CODE: i32 = 10055;

#[inline]
fn is_transient_send_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::WouldBlock
        || err.raw_os_error() == Some(WSAENOBUFS_ERROR_CODE)
}

#[inline]
fn send_packet_with_retry<F>(mut send_fn: F) -> std::io::Result<usize>
where
    F: FnMut() -> std::io::Result<usize>,
{
    let mut attempt = 0usize;
    loop {
        match send_fn() {
            Ok(bytes) => return Ok(bytes),
            Err(err) if attempt < MAX_TRANSIENT_SEND_RETRIES && is_transient_send_error(&err) => {
                attempt += 1;
                if attempt == 1 {
                    std::thread::yield_now();
                } else {
                    accurate_sleep(Duration::from_micros(50 * (attempt - 1) as u64));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

#[inline]
fn send_to_with_retry(
    socket: &impl Datagram,
    packet: &[u8],
    target_addr: SocketAddr,
) -> std::io::Result<usize> {
    send_packet_with_retry(|| {
        let n = socket.send_datagram(packet, target_addr)?;
        if n != packet.len() {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        Ok(n)
    })
}

#[derive(Debug, Clone, Copy)]
pub struct NackRateLimitConfig {
    pub per_frame_cooldown: Duration,
    pub max_packets_per_frame: usize,
    pub rate_per_sec: f64,
    pub burst_capacity: f64,
}

impl Default for NackRateLimitConfig {
    fn default() -> Self {
        Self {
            per_frame_cooldown: DEFAULT_NACK_PER_FRAME_COOLDOWN,
            max_packets_per_frame: DEFAULT_NACK_MAX_PACKETS_PER_FRAME,
            rate_per_sec: DEFAULT_NACK_RATE_PER_SEC,
            burst_capacity: DEFAULT_NACK_BURST_CAPACITY,
        }
    }
}

struct NackRetransmitState {
    config: NackRateLimitConfig,
    tokens: f64,
    last_refill: Instant,
    indices_scratch: Vec<u16>,
    matched_scratch: Vec<(u16, Option<Instant>)>,
    packets_scratch: Vec<Vec<u8>>,
}

impl NackRetransmitState {
    fn new(config: NackRateLimitConfig) -> Self {
        Self {
            tokens: config.burst_capacity.max(0.0),
            last_refill: Instant::now(),
            indices_scratch: Vec::with_capacity(MAX_NACK_INDICES_PER_REQUEST),
            matched_scratch: Vec::with_capacity(MAX_NACK_INDICES_PER_REQUEST),
            packets_scratch: Vec::with_capacity(MAX_NACK_INDICES_PER_REQUEST),
            config,
        }
    }
}

pub trait Datagram {
    fn wire_overhead(&self) -> usize {
        0
    }
    fn outbound_kbps(&self) -> u32 {
        0
    }
    fn outbound_delay(&self) -> Duration {
        Duration::ZERO
    }
    fn send_datagram(&self, data: &[u8], target: SocketAddr) -> std::io::Result<usize>;
}
impl Datagram for UdpSocket {
    fn send_datagram(&self, data: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        self.send_to(data, target)
    }
}
pub struct PacedSender<S = UdpSocket> {
    bounded: bool,
    socket: Arc<S>,
    pacer: PacketPacer,
    nack_buffer: Arc<Mutex<NackBuffer>>,
    nack_state: Mutex<NackRetransmitState>,
    target_fps: AtomicU32,
}

impl<S: Datagram> PacedSender<S> {
    pub fn new(socket: Arc<S>, target_fps: u32) -> Self {
        Self {
            bounded: true,
            socket,
            pacer: PacketPacer::default(),
            nack_buffer: Arc::new(Mutex::new(NackBuffer::new())),
            nack_state: Mutex::new(NackRetransmitState::new(NackRateLimitConfig::default())),
            target_fps: AtomicU32::new(target_fps),
        }
    }

    pub fn with_pacer(
        socket: Arc<S>,
        pacer: PacketPacer,
        nack_buffer: Arc<Mutex<NackBuffer>>,
        target_fps: u32,
    ) -> Self {
        Self {
            bounded: true,
            socket,
            pacer,
            nack_buffer,
            nack_state: Mutex::new(NackRetransmitState::new(NackRateLimitConfig::default())),
            target_fps: AtomicU32::new(target_fps),
        }
    }

    pub fn with_nack_rate_limit(
        socket: Arc<S>,
        pacer: PacketPacer,
        nack_buffer: Arc<Mutex<NackBuffer>>,
        target_fps: u32,
        nack_config: NackRateLimitConfig,
    ) -> Self {
        Self {
            bounded: true,
            socket,
            pacer,
            nack_buffer,
            nack_state: Mutex::new(NackRetransmitState::new(nack_config)),
            target_fps: AtomicU32::new(target_fps),
        }
    }

    pub fn nack_buffer(&self) -> Arc<Mutex<NackBuffer>> {
        Arc::clone(&self.nack_buffer)
    }

    pub fn with_bounded_bursts(mut self, enabled: bool) -> Self {
        self.bounded = enabled;
        self
    }

    pub fn target_fps(&self) -> u32 {
        self.target_fps.load(Ordering::Relaxed)
    }

    pub fn set_target_fps(&self, fps: u32) {
        self.target_fps.store(fps, Ordering::Relaxed);
    }

    /// Отправить все пакеты одного кадра с пейсингом и сохранением в NACK-буфер
    pub fn send_frame_packets(
        &self,
        frame_id: u32,
        packets: &[Vec<u8>],
        target_addr: SocketAddr,
    ) -> Result<(), std::io::Error> {
        self.send_frame_while(frame_id, packets, target_addr, || true)
            .map(|_| ())
            .map_err(|(_, e)| e)
    }

    pub fn send_frame_while(
        &self,
        frame_id: u32,
        packets: &[Vec<u8>],
        target: SocketAddr,
        active: impl Fn() -> bool,
    ) -> Result<usize, (usize, std::io::Error)> {
        if packets.is_empty() {
            return Ok(0);
        }
        if packets.len() > core_protocol::MAX_PACKETS_PER_FRAME {
            return Err((0, std::io::ErrorKind::InvalidInput.into()));
        }
        if !active() {
            return Err((0, std::io::ErrorKind::Interrupted.into()));
        }
        self.nack_buffer.lock().begin_frame(frame_id);
        let result = self.send_batches(frame_id, packets, target, None, true, active);
        if result.is_err() {
            self.nack_buffer.lock().discard(frame_id);
        }
        result
    }

    fn send_batches(
        &self,
        frame_id: u32,
        packets: &[Vec<u8>],
        target: SocketAddr,
        repair_cap: Option<usize>,
        record_in_nack: bool,
        active: impl Fn() -> bool,
    ) -> Result<usize, (usize, std::io::Error)> {
        let repairs = repair_cap.is_some();
        let mut schedule = if repairs {
            BurstSchedule {
                burst_size: packets.len(),
                burst_count: 1,
                burst_interval: Duration::ZERO,
            }
        } else {
            self.pacer
                .calculate_burst_schedule(packets.len(), self.target_fps())
        };
        let overhead = self.socket.wire_overhead();
        if self.bounded {
            let largest = packets.iter().map(Vec::len).max().unwrap_or_default() + overhead;
            schedule = schedule.bounded(packets.len(), largest, repair_cap.unwrap_or(usize::MAX));
            if !repairs {
                let bytes = packets.iter().map(|p| p.len() + overhead + 48).sum();
                schedule = schedule.for_rate(packets.len(), bytes, self.socket.outbound_kbps());
            }
        }
        let start = Instant::now();
        let mut deadline = start;
        let mut sent = 0;
        let mut buffered_up_to = 0;
        let mut previous = start;
        while sent < packets.len() {
            sleep_until(deadline);
            if !active() {
                return Err((sent, std::io::ErrorKind::Interrupted.into()));
            }
            if record_in_nack {
                let burst_end = (sent + schedule.burst_size).min(packets.len());
                if burst_end > buffered_up_to {
                    let mut nb = self.nack_buffer.lock();
                    for (offset, packet) in packets[buffered_up_to..burst_end].iter().enumerate() {
                        nb.buffer_packet_slice(frame_id, (buffered_up_to + offset) as u16, packet);
                    }
                    buffered_up_to = burst_end;
                }
            }
            let opened = Instant::now();
            let first = sent;
            let mut bytes = 0;
            let mut failure = None;
            while sent < packets.len() && sent - first < schedule.burst_size {
                if self.bounded && sent != first && opened.elapsed() >= BURST_TIME {
                    break;
                }
                let packet = &packets[sent];
                if let Err(e) = send_to_with_retry(self.socket.as_ref(), packet, target) {
                    failure = Some(e);
                    break;
                }
                let now = Instant::now();
                tracing::trace!(
                    frame_id,
                    repairs,
                    index = sent,
                    interval_us = now.duration_since(previous).as_micros() as u64,
                    "datagram sent"
                );
                previous = now;
                bytes += packet.len() + overhead;
                sent += 1;
            }
            let end = Instant::now();
            tracing::trace!(
                frame_id,
                repairs,
                first,
                count = sent - first,
                bytes,
                duration_us = end.duration_since(opened).as_micros() as u64,
                late_us = opened.saturating_duration_since(deadline).as_micros() as u64,
                failed = failure.is_some(),
                "send burst"
            );
            if let Some(e) = failure {
                return Err((sent, e));
            }
            deadline = start + schedule.next(sent, end.duration_since(start), self.bounded);
        }
        Ok(sent)
    }

    /// Повторная отправка пакетов по запросу NACK клиента с защитой от NACK-шторма.
    ///
    /// - Дедуплицирует и ограничивает число индексов (`<= 32`).
    /// - Применяет покадровый cooldown/бюджет и глобальный token bucket (пакетов/сек).
    /// - Копирует датаграммы в переиспользуемый scratch-буфер и освобождает `nack_buffer.lock()`
    ///   ДО выполнения сетевых вызовов `send_to`.
    pub fn handle_nack_retransmit(
        &self,
        frame_id: u32,
        missing_indices: &[u16],
        target_addr: SocketAddr,
    ) -> usize {
        self.retransmit_while(frame_id, missing_indices, target_addr, false, || true)
    }

    pub fn retransmit_while(
        &self,
        frame_id: u32,
        missing_indices: &[u16],
        target_addr: SocketAddr,
        audio: bool,
        active: impl Fn() -> bool,
    ) -> usize {
        if missing_indices.is_empty() {
            return 0;
        }

        let mut state = self.nack_state.lock();
        let now = Instant::now();

        let elapsed_secs = now
            .saturating_duration_since(state.last_refill)
            .as_secs_f64();
        state.last_refill = now;
        state.tokens = (state.tokens + elapsed_secs * state.config.rate_per_sec)
            .min(state.config.burst_capacity);
        if state.tokens < 1.0 {
            return 0;
        }

        let mut nb = self.nack_buffer.lock();
        let now = Instant::now();
        let Some((budget, is_keyframe)) = nb.budget_with_kind(frame_id, now) else {
            state.tokens -= 1.0;
            tracing::trace!(frame_id, "repair history miss");
            return 0;
        };
        let max_packets_for_frame = if is_keyframe {
            state
                .config
                .max_packets_per_frame
                .saturating_mul(2)
                .min(core_protocol::MAX_PACKETS_PER_FRAME)
        } else {
            state.config.max_packets_per_frame
        };
        let remaining_frame_budget = max_packets_for_frame.saturating_sub(budget.sent);
        let pressure = self.bounded && self.socket.outbound_delay() >= Duration::from_millis(60);
        let allowed_count = MAX_NACK_INDICES_PER_REQUEST
            .min(if pressure {
                4
            } else {
                MAX_NACK_INDICES_PER_REQUEST
            })
            .min(remaining_frame_budget)
            .min(state.tokens.floor() as usize);
        if allowed_count == 0 {
            return 0;
        }

        // Стековый bitset для O(1) дедупликации, отсечения невалидных индексов и покадрового cooldown по индексу
        let mut seen = [0u64; core_protocol::MAX_PACKETS_PER_FRAME.div_ceil(64)];
        state.indices_scratch.clear();
        for &idx in missing_indices
            .iter()
            .take(core_protocol::MAX_PACKETS_PER_FRAME)
        {
            let idx_usize = idx as usize;
            if idx_usize >= core_protocol::MAX_PACKETS_PER_FRAME {
                continue;
            }
            let word = idx_usize >> 6;
            let bit = 1u64 << (idx_usize & 63);
            if (seen[word] & bit) == 0 {
                seen[word] |= bit;
                if budget.in_cooldown(idx, now, state.config.per_frame_cooldown) {
                    continue;
                }
                state.indices_scratch.push(idx);
                if state.indices_scratch.len() >= allowed_count {
                    break;
                }
            }
        }

        if state.indices_scratch.is_empty() {
            return 0;
        }

        // Копируем пакеты под кратковременной блокировкой и освобождаем nack_buffer ДО send_to
        let copied_count = {
            let state_ref = &mut *state;
            let indices = &state_ref.indices_scratch;
            let matched = &mut state_ref.matched_scratch;
            let scratch = &mut state_ref.packets_scratch;
            matched.clear();
            let mut count = 0usize;

            nb.visit_indexed_at(frame_id, indices, now, |idx, pkt| {
                if count == scratch.len() {
                    scratch.push(Vec::with_capacity(pkt.len().max(1440)));
                }
                let dst = &mut scratch[count];
                dst.clear();
                dst.extend_from_slice(pkt);
                matched.push((idx, None));
                count += 1;
            });
            count
        };

        if copied_count == 0 {
            state.tokens = (state.tokens - 1.0).max(0.0);
            return 0;
        }
        state.tokens = (state.tokens - copied_count as f64).max(0.0);
        if let Some(budget) = nb.budget(frame_id, now) {
            for (idx, previous) in &mut state.matched_scratch[..copied_count] {
                *previous = budget.last_for(*idx);
                budget.mark_sent(*idx, now);
            }
            budget.sent += copied_count;
        }
        drop(nb);

        let packets = std::mem::take(&mut state.packets_scratch);
        let matched = std::mem::take(&mut state.matched_scratch);
        drop(state);
        tracing::trace!(
            frame_id,
            copied_count,
            history_us = now.elapsed().as_micros() as u64,
            "repair prepared"
        );
        let valid = || {
            active()
                && self
                    .nack_buffer
                    .lock()
                    .budget(frame_id, Instant::now())
                    .is_some()
        };
        let cap = if pressure {
            2
        } else if audio {
            4
        } else {
            8
        };
        let sent = self
            .send_batches(
                frame_id,
                &packets[..copied_count],
                target_addr,
                Some(cap),
                false,
                valid,
            )
            .unwrap_or_else(|(sent, error)| {
                tracing::debug!(frame_id, sent, %error, "repair interrupted");
                sent
            });
        let mut state = self.nack_state.lock();
        if sent < copied_count {
            let unsent = &matched[sent..copied_count];
            if let Some(budget) = self.nack_buffer.lock().budget(frame_id, Instant::now()) {
                budget.rollback_unsent(unsent);
            }
            state.tokens = (state.tokens + unsent.len() as f64).min(state.config.burst_capacity);
        }
        state.packets_scratch = packets;
        state.matched_scratch = matched;
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe {
        calls: AtomicU32,
        fail_at: u32,
        pressure: bool,
    }

    impl Datagram for Probe {
        fn wire_overhead(&self) -> usize {
            24
        }
        fn outbound_delay(&self) -> Duration {
            Duration::from_millis(if self.pressure { 70 } else { 0 })
        }
        fn send_datagram(&self, data: &[u8], _: SocketAddr) -> std::io::Result<usize> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == self.fail_at {
                return Err(std::io::ErrorKind::NetworkDown.into());
            }
            Ok(data.len())
        }
    }

    #[test]
    fn failed_and_cancelled_frames_are_not_repairable() {
        let target = "127.0.0.1:42".parse().unwrap();
        let probe = Arc::new(Probe {
            calls: AtomicU32::new(0),
            fail_at: 7,
            pressure: false,
        });
        let sender = PacedSender::new(probe.clone(), 144);
        let packets = vec![vec![0; 1240]; 100];
        let (sent, e) = sender
            .send_frame_while(1, &packets, target, || true)
            .unwrap_err();
        assert_eq!((sent, e.kind()), (7, std::io::ErrorKind::NetworkDown));
        assert_eq!(sender.handle_nack_retransmit(1, &[1, 8], target), 0);
        let (sent, e) = sender
            .send_frame_while(2, &packets, target, || {
                probe.calls.load(Ordering::Relaxed) == 8
            })
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::Interrupted);
        assert!((1..=19).contains(&sent));
        assert_eq!(sender.nack_buffer.lock().frame_count(), 0);
        sender.send_frame_packets(3, &packets[..1], target).unwrap();
        assert_eq!(sender.handle_nack_retransmit(3, &[0], target), 1);
    }

    #[test]
    fn audio_limits_repair_batches_and_pressure_limits_total() {
        let target = "127.0.0.1:42".parse().unwrap();
        for (pressure, audio, cap, total) in [
            (false, true, 4, 32),
            (false, false, 8, 32),
            (true, true, 2, 4),
        ] {
            let probe = Arc::new(Probe {
                calls: AtomicU32::new(0),
                fail_at: u32::MAX,
                pressure,
            });
            let sender = PacedSender::new(probe.clone(), 144);
            sender
                .send_frame_packets(7, &vec![vec![0; 1240]; 32], target)
                .unwrap();
            let last = std::cell::Cell::new(32);
            let sent =
                sender.retransmit_while(7, &(0..32).collect::<Vec<_>>(), target, audio, || {
                    assert!(sender.nack_buffer.try_lock().is_some());
                    assert!(sender.nack_state.try_lock().is_some());
                    let n = probe.calls.load(Ordering::Relaxed);
                    assert!(n - last.replace(n) <= cap);
                    true
                });
            assert!(probe.calls.load(Ordering::Relaxed) - last.get() <= cap);
            assert_eq!(sent, total);
        }
    }

    #[test]
    fn test_handle_nack_retransmit_cap_dedup_and_rate_limits() {
        let sender_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target_addr = recv_sock.local_addr().unwrap();

        let nack_buf = Arc::new(Mutex::new(NackBuffer::new()));
        let config = NackRateLimitConfig {
            per_frame_cooldown: Duration::from_millis(20),
            max_packets_per_frame: 40,
            rate_per_sec: 10.0,
            burst_capacity: 40.0,
        };
        let paced = PacedSender::with_nack_rate_limit(
            sender_sock,
            PacketPacer::default(),
            nack_buf,
            60,
            config,
        );

        // Send 45 packets for frame 1 and 45 packets for frame 2
        let pkts1: Vec<Vec<u8>> = (0..45u16).map(|i| vec![1u8, i as u8]).collect();
        let pkts2: Vec<Vec<u8>> = (0..45u16).map(|i| vec![2u8, i as u8]).collect();
        paced.send_frame_packets(1, &pkts1, target_addr).unwrap();
        paced.send_frame_packets(2, &pkts2, target_addr).unwrap();

        // Drain initial frame sends
        recv_sock
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut buf = [0u8; 64];
        for _ in 0..90 {
            let _ = recv_sock.recv_from(&mut buf);
        }

        // Request 40 unique indices with duplicates (80 items) -> deduplicated and capped at <= 32
        let mut req_indices = Vec::new();
        for idx in 0..40u16 {
            req_indices.push(idx);
            req_indices.push(idx);
        }
        let sent_first = paced.handle_nack_retransmit(1, &req_indices, target_addr);
        assert_eq!(sent_first, MAX_NACK_INDICES_PER_REQUEST);

        // Immediate repeat for frame 1 is blocked by per-frame cooldown
        assert_eq!(paced.handle_nack_retransmit(1, &[0, 1, 2], target_addr), 0);

        // Frame 2 still has ~8 tokens left in burst_capacity (40 - 32 = 8)
        let sent_second =
            paced.handle_nack_retransmit(2, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], target_addr);
        assert_eq!(sent_second, 8);

        // Token bucket is now empty -> frame 3 is throttled
        paced.send_frame_packets(3, &pkts1, target_addr).unwrap();
        assert_eq!(paced.handle_nack_retransmit(3, &[0, 1], target_addr), 0);
    }

    #[test]
    fn unknown_frames_consume_budget_without_polluting_history() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let addr = sock.local_addr().unwrap();
        let paced = PacedSender::new(sock, 60);
        let before = paced.nack_state.lock().tokens;
        assert_eq!(paced.handle_nack_retransmit(456, &[0], addr), 0);
        let state = paced.nack_state.lock();
        assert!(state.tokens < before);
        assert_eq!(paced.nack_buffer.lock().frame_count(), 0);
    }
    #[test]
    fn test_send_frame_packets_nanosecond_pacing_bounded_duration() {
        let sender_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target_addr = recv_sock.local_addr().unwrap();

        let paced = PacedSender::new(sender_sock, 120);
        let pkts: Vec<Vec<u8>> = (0..30u16).map(|i| vec![0xAA, i as u8]).collect();

        let start = Instant::now();
        paced.send_frame_packets(7, &pkts, target_addr).unwrap();
        let elapsed = start.elapsed();

        // 120 FPS * 0.25 pacing_factor = ~2.08ms window; should finish promptly without runaway delay
        assert!(elapsed < Duration::from_millis(25));
    }

    #[test]
    fn test_send_packet_with_retry_handles_wouldblock_and_wsaenobufs() {
        // 1. WouldBlock succeeds on 3rd attempt
        let mut attempts = 0usize;
        let res = send_packet_with_retry(|| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            } else {
                Ok(128)
            }
        });
        assert_eq!(res.unwrap(), 128);
        assert_eq!(attempts, 3);

        // 2. Windows WSAENOBUFS (10055) retries and succeeds on final allowed retry
        let mut nobufs_attempts = 0usize;
        let res = send_packet_with_retry(|| {
            nobufs_attempts += 1;
            if nobufs_attempts <= MAX_TRANSIENT_SEND_RETRIES {
                Err(std::io::Error::from_raw_os_error(WSAENOBUFS_ERROR_CODE))
            } else {
                Ok(256)
            }
        });
        assert_eq!(res.unwrap(), 256);
        assert_eq!(nobufs_attempts, MAX_TRANSIENT_SEND_RETRIES + 1);

        // 3. Exhausting retries returns the last transient error
        let mut exhausted_attempts = 0usize;
        let err = send_packet_with_retry(|| {
            exhausted_attempts += 1;
            Err(std::io::Error::from_raw_os_error(WSAENOBUFS_ERROR_CODE))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WSAENOBUFS_ERROR_CODE));
        assert_eq!(exhausted_attempts, MAX_TRANSIENT_SEND_RETRIES + 1);

        // 4. Non-transient errors fail immediately without retry
        let mut fatal_attempts = 0usize;
        let err = send_packet_with_retry(|| {
            fatal_attempts += 1;
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
        assert_eq!(fatal_attempts, 1);
    }

    #[test]
    fn disjoint_nack_batch_bypasses_per_index_cooldown_and_keyframe_gets_double_budget() {
        let target = "127.0.0.1:42".parse().unwrap();
        let probe = Arc::new(Probe {
            calls: AtomicU32::new(0),
            fail_at: u32::MAX,
            pressure: false,
        });
        let config = NackRateLimitConfig {
            per_frame_cooldown: Duration::from_millis(50),
            max_packets_per_frame: DEFAULT_NACK_MAX_PACKETS_PER_FRAME,
            rate_per_sec: 1000.0,
            burst_capacity: 256.0,
        };
        let sender = PacedSender::with_nack_rate_limit(
            probe,
            PacketPacer::default(),
            Arc::new(Mutex::new(NackBuffer::new())),
            144,
            config,
        );

        let kf_pkts =
            core_protocol::FramePacketizer::packetize_to_datagrams(1, 10, 100, true, &[7; 140], 1);
        sender.send_frame_packets(10, &kf_pkts, target).unwrap();

        let batch1: Vec<u16> = (0..32).collect();
        let batch2: Vec<u16> = (32..64).collect();
        let batch3: Vec<u16> = (64..96).collect();
        let batch4: Vec<u16> = (96..128).collect();
        let batch5: Vec<u16> = (128..140).collect();

        assert_eq!(sender.handle_nack_retransmit(10, &batch1, target), 32);
        // Repeating the same indices is blocked by per-index cooldown
        assert_eq!(sender.handle_nack_retransmit(10, &[0, 1, 2], target), 0);
        // Disjoint batches for the same keyframe succeed immediately up to 128 packets
        assert_eq!(sender.handle_nack_retransmit(10, &batch2, target), 32);
        assert_eq!(sender.handle_nack_retransmit(10, &batch3, target), 32);
        assert_eq!(sender.handle_nack_retransmit(10, &batch4, target), 32);
        assert_eq!(sender.handle_nack_retransmit(10, &batch5, target), 0);

        // P-frame remains capped at 64 retransmitted packets
        let p_pkts =
            core_protocol::FramePacketizer::packetize_to_datagrams(1, 11, 200, false, &[8; 80], 1);
        sender.send_frame_packets(11, &p_pkts, target).unwrap();
        assert_eq!(sender.handle_nack_retransmit(11, &batch1, target), 32);
        assert_eq!(sender.handle_nack_retransmit(11, &batch2, target), 32);
        assert_eq!(sender.handle_nack_retransmit(11, &batch3, target), 0);
    }

    #[test]
    fn failed_retransmit_refunds_unsent_tokens_and_frame_budget() {
        let target = "127.0.0.1:42".parse().unwrap();
        let probe = Arc::new(Probe {
            calls: AtomicU32::new(0),
            fail_at: 34, // fail on 3rd packet of retransmit after 32 initial sends
            pressure: false,
        });
        let config = NackRateLimitConfig {
            per_frame_cooldown: Duration::from_millis(50),
            max_packets_per_frame: 10,
            rate_per_sec: 0.0,
            burst_capacity: 10.0,
        };
        let sender = PacedSender::with_nack_rate_limit(
            probe,
            PacketPacer::default(),
            Arc::new(Mutex::new(NackBuffer::new())),
            144,
            config,
        );
        let pkts = vec![vec![0; 1240]; 32];
        sender.send_frame_packets(5, &pkts, target).unwrap();

        let sent = sender.handle_nack_retransmit(5, &[0, 1, 2, 3, 4], target);
        assert_eq!(sent, 2);
        let tokens = sender.nack_state.lock().tokens;
        assert!((tokens - 8.0).abs() < f64::EPSILON);
        let nb = sender.nack_buffer();
        let mut guard = nb.lock();
        let budget = guard.budget(5, Instant::now()).unwrap();
        assert_eq!(budget.sent, 2);
        assert!(!budget.in_cooldown(2, Instant::now(), config.per_frame_cooldown));
        assert!(budget.in_cooldown(0, Instant::now(), config.per_frame_cooldown));
    }
}
