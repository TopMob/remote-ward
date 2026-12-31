use std::time::Duration;

/// Минимальный интервал между пачками (burst) для предотвращения busy-spin на 60–120 FPS
const MIN_BURST_INTERVAL_NS: u128 = 750_000; // 0.75 мс
pub const BURST_BYTES: usize = 24 * 1024;
pub const BURST_TIME: Duration = Duration::from_micros(350);
pub const BURST_GAP: Duration = Duration::from_micros(160);

/// План отправки кадра пачками с наносекундными абсолютными смещениями
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BurstSchedule {
    pub burst_size: usize,
    pub burst_count: usize,
    pub burst_interval: Duration,
}

impl BurstSchedule {
    pub fn bounded(self, packets: usize, largest: usize, cap: usize) -> Self {
        let burst_size = self
            .burst_size
            .min(cap.max(1))
            .min((BURST_BYTES / largest.max(1)).max(1));
        let burst_count = packets.div_ceil(burst_size);
        let span = self.deadline_offset(self.burst_count.saturating_sub(1));
        Self {
            burst_size,
            burst_count,
            burst_interval: span / burst_count.saturating_sub(1).max(1) as u32,
        }
    }

    pub(crate) fn for_rate(mut self, packets: usize, bytes: usize, kbps: u32) -> Self {
        if kbps == 0 || packets < 2 {
            return self;
        }
        let wire_ns = (bytes as u64).saturating_mul(8_000_000) / u64::from(kbps);
        let span_ns = wire_ns.min(24_000_000);
        let bursts = (span_ns / MIN_BURST_INTERVAL_NS as u64).max(1) as usize;
        self = self.bounded(packets, 1, packets.div_ceil(bursts));
        let interval = Duration::from_nanos(span_ns / self.burst_count as u64);
        self.burst_interval = self.burst_interval.max(interval);
        self
    }

    pub fn next(&self, sent: usize, elapsed: Duration, bounded: bool) -> Duration {
        let nominal = self.deadline_offset(sent / self.burst_size);
        if bounded {
            nominal.max(elapsed + BURST_GAP)
        } else {
            nominal
        }
    }

    /// Абсолютное смещение дедлайна от `frame_start` для пачки с индексом `burst_index`
    #[inline]
    pub fn deadline_offset(&self, burst_index: usize) -> Duration {
        let nanos = self
            .burst_interval
            .as_nanos()
            .saturating_mul(burst_index as u128);
        Duration::from_nanos(nanos.min(u64::MAX as u128) as u64)
    }
}

/// Калькулятор интервалов пейсинга для плавной отправки датаграмм видеокадра
pub struct PacketPacer {
    /// Доля времени кадра, на которую растягивается отправка (например, 0.25 = 25% от интервала кадра)
    pacing_factor: f32,
}

impl Default for PacketPacer {
    fn default() -> Self {
        Self {
            pacing_factor: 0.25,
        }
    }
}

impl PacketPacer {
    pub fn new(pacing_factor: f32) -> Self {
        let clamped = if pacing_factor.is_finite() {
            pacing_factor.clamp(0.1, 0.95)
        } else {
            0.25
        };
        Self {
            pacing_factor: clamped,
        }
    }

    /// Полное окно пейсинга для одного кадра с наносекундной точностью
    #[inline]
    pub fn pacing_window(&self, target_fps: u32) -> Duration {
        if target_fps == 0 {
            return Duration::ZERO;
        }
        let pacing_window_ns = (1_000_000_000.0 / target_fps as f64) * (self.pacing_factor as f64);
        Duration::from_nanos(pacing_window_ns.round().max(0.0) as u64)
    }

    /// Рассчитать рекомендуемую задержку между отправками фрагментов кадра (в наносекундах)
    pub fn calculate_packet_delay(&self, total_packets: usize, target_fps: u32) -> Duration {
        if total_packets <= 1 || target_fps == 0 {
            return Duration::ZERO;
        }

        let window_ns = self.pacing_window(target_fps).as_nanos();
        let per_packet_ns = (window_ns / (total_packets - 1) as u128) as u64;

        Duration::from_nanos(per_packet_ns)
    }

    /// Рассчитать укрупненное расписание пачек (bursts) с наносекундным интервалом.
    ///
    /// Объединяет пакеты в пачки так, чтобы интервал между снами был достаточен для
    /// системного waitable timer / sleep без 100% загрузки CPU в busy-spin.
    pub fn calculate_burst_schedule(&self, total_packets: usize, target_fps: u32) -> BurstSchedule {
        if total_packets <= 2 || target_fps == 0 {
            return BurstSchedule {
                burst_size: total_packets.max(1),
                burst_count: 1,
                burst_interval: Duration::ZERO,
            };
        }

        let window_ns = self.pacing_window(target_fps).as_nanos();
        if window_ns < MIN_BURST_INTERVAL_NS {
            return BurstSchedule {
                burst_size: total_packets,
                burst_count: 1,
                burst_interval: Duration::ZERO,
            };
        }

        let max_bursts = (window_ns / MIN_BURST_INTERVAL_NS).max(1) as usize;
        let burst_size = total_packets.div_ceil(max_bursts).max(2).min(total_packets);
        let burst_count = total_packets.div_ceil(burst_size);
        if burst_count <= 1 {
            return BurstSchedule {
                burst_size: total_packets,
                burst_count: 1,
                burst_interval: Duration::ZERO,
            };
        }

        let burst_interval_ns = (window_ns / (burst_count - 1) as u128) as u64;
        BurstSchedule {
            burst_size,
            burst_count,
            burst_interval: Duration::from_nanos(burst_interval_ns),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_budget_spreads_high_fps_bursts_without_unbounded_keyframe_wait() {
        let base = PacketPacer::default()
            .calculate_burst_schedule(64, 144)
            .bounded(64, 1300, usize::MAX);
        let slow = base.for_rate(64, 80_000, 32_000);
        let fast = base.for_rate(64, 80_000, 100_000);
        assert!(slow.deadline_offset(slow.burst_count - 1) >= Duration::from_millis(18));
        assert!(fast.deadline_offset(fast.burst_count - 1) <= Duration::from_millis(7));
        let low_fps = PacketPacer::default()
            .calculate_burst_schedule(12, 15)
            .for_rate(12, 15000, 5000);
        assert!(low_fps.deadline_offset(low_fps.burst_count - 1) <= Duration::from_millis(24));
        let huge = base.for_rate(64, 80_000, 1000);
        assert!(huge.deadline_offset(huge.burst_count - 1) <= Duration::from_millis(24));
    }

    #[test]
    fn late_wakeup_does_not_merge_bursts_or_bank_idle_credit() {
        let schedule = PacketPacer::default()
            .calculate_burst_schedule(240, 144)
            .bounded(240, 1264, usize::MAX);
        assert_eq!(schedule.burst_size, 19);
        for elapsed in [Duration::from_millis(12), Duration::from_secs(30)] {
            for sent in [1, 19, 38, 57] {
                assert_eq!(schedule.next(sent, elapsed, true), elapsed + BURST_GAP);
            }
        }
    }

    #[test]
    fn test_pacer_calculation() {
        let pacer = PacketPacer::new(0.6); // 60% от 16.66 мс (60 FPS) = ~10 мс окно отправки
        let delay = pacer.calculate_packet_delay(20, 60);

        // 10 000 мкс / (20 - 1) интервалов = ~526 мкс на пакет
        assert!(delay.as_micros() >= 500 && delay.as_micros() <= 560);
    }

    #[test]
    fn test_single_packet_zero_delay() {
        let pacer = PacketPacer::default();
        let delay = pacer.calculate_packet_delay(1, 60);
        assert_eq!(delay, Duration::ZERO);
    }

    #[test]
    fn test_nanosecond_precision_and_burst_coalescing() {
        let pacer = PacketPacer::default(); // 25% of frame interval
                                            // Even 2000 packets at 120 FPS keeps non-zero nanosecond per-packet delay
        let delay = pacer.calculate_packet_delay(2000, 120);
        assert!(delay > Duration::ZERO);
        assert!(delay.as_nanos() >= 1_000);

        // Coalesced bursts at 60 FPS and 120 FPS avoid sub-500us busy-spin sleeps
        // and span the full pacing window across (burst_count - 1) inter-burst gaps.
        for fps in [60u32, 120u32, 144u32] {
            let sched = pacer.calculate_burst_schedule(60, fps);
            assert!(sched.burst_count >= 2);
            assert!(sched.burst_interval >= Duration::from_micros(500));
            let total_span = sched.deadline_offset(sched.burst_count - 1);
            let window = pacer.pacing_window(fps);
            assert!(total_span <= window + Duration::from_micros(1));
            assert!(
                total_span + Duration::from_micros(5) >= window,
                "burst schedule at {} FPS should span full pacing window ({:?} vs {:?})",
                fps,
                total_span,
                window
            );
        }

        // NaN pacing factor falls back cleanly instead of disabling pacing
        let nan_pacer = PacketPacer::new(f32::NAN);
        assert!(nan_pacer.pacing_window(60) > Duration::ZERO);
    }

    #[test]
    fn bounded_schedule_splits_large_idr_at_high_fps() {
        for fps in [120u32, 144u32] {
            let schedule = PacketPacer::default()
                .calculate_burst_schedule(300, fps)
                .bounded(300, 1264, usize::MAX);
            assert!(
                schedule.burst_count >= 16,
                "expected >= 16 bursts at {fps} FPS, got {}",
                schedule.burst_count
            );
            assert!(schedule.burst_size * 1264 <= BURST_BYTES);
            assert_eq!(
                schedule.next(schedule.burst_size, Duration::ZERO, true),
                BURST_GAP.max(schedule.deadline_offset(1))
            );
        }
    }
}
