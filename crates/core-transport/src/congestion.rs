use std::time::{Duration, Instant};
mod trend;
pub use trend::{DelaySignal, DeliveryReport};

/// Период оконного обновления базового `min_rtt_us` при смене маршрута сети
pub const DEFAULT_MIN_RTT_WINDOW: Duration = Duration::from_secs(15);

/// Параметры адаптивного контроллера битрейта и перегрузки сети
#[derive(Debug, Clone)]
pub struct CongestionConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    /// Порог превышения задержки относительно базового RTT для выявления bufferbloat в роутере (микросекунды)
    pub bufferbloat_threshold_us: u32,
}

impl Default for CongestionConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: core_protocol::MIN_VIDEO_KBPS,
            max_bitrate_kbps: core_protocol::MAX_VIDEO_KBPS,
            initial_bitrate_kbps: 25_000,
            bufferbloat_threshold_us: 15_000, // 15 мс очередь в буфере роутера
        }
    }
}

/// Адаптивный контроллер битрейта (ABR / Congestion Controller) на базе задержки и потерь (Delay & Loss sensitive)
#[derive(Clone)]
pub struct CongestionController {
    trend: trend::Trend,
    config: CongestionConfig,
    current_bitrate_kbps: u32,
    smoothed_rtt_us: f32,
    min_rtt_us: u32,
    min_rtt_window: Duration,
    min_rtt_set_at: Instant,
    candidate_min_rtt_us: u32,
    candidate_window_started_at: Instant,
    low_rate_since: Option<Instant>,
    needs_keyframe: bool,
    previous_backoff: bool,
    severe_loss: bool,
    clean_reports: u32,
    recovering_capacity: bool,
    capture_divisor: u32,
    clean_capture_reports: u32,
}

impl CongestionController {
    pub fn new(mut config: CongestionConfig) -> Self {
        if config.max_bitrate_kbps < config.min_bitrate_kbps {
            config.max_bitrate_kbps = config.min_bitrate_kbps;
        }
        let initial = config
            .initial_bitrate_kbps
            .clamp(config.min_bitrate_kbps, config.max_bitrate_kbps);
        let now = Instant::now();
        Self {
            trend: trend::Trend::default(),
            config,
            current_bitrate_kbps: initial,
            smoothed_rtt_us: 0.0,
            min_rtt_us: u32::MAX,
            min_rtt_window: DEFAULT_MIN_RTT_WINDOW,
            min_rtt_set_at: now,
            candidate_min_rtt_us: u32::MAX,
            candidate_window_started_at: now,
            low_rate_since: None,
            needs_keyframe: false,
            previous_backoff: false,
            severe_loss: false,
            clean_reports: 0,
            recovering_capacity: false,
            capture_divisor: 1,
            clean_capture_reports: 0,
        }
    }

    pub fn capture_fps(&self, requested: u32) -> u32 {
        (requested / self.capture_divisor)
            .max(core_protocol::MIN_FPS)
            .min(requested)
    }

    pub fn bitrate_ceiling(&self) -> u32 {
        self.config.max_bitrate_kbps
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    pub fn min_rtt_us(&self) -> Option<u32> {
        (self.min_rtt_us != u32::MAX).then_some(self.min_rtt_us)
    }

    pub fn take_keyframe_request(&mut self) -> bool {
        let req = self.needs_keyframe;
        self.needs_keyframe = false;
        req
    }

    pub fn smoothed_rtt_us(&self) -> u32 {
        self.smoothed_rtt_us as u32
    }

    /// Принудительно установить целевой битрейт
    pub fn set_target_bitrate(&mut self, bitrate_kbps: u32) {
        self.current_bitrate_kbps =
            bitrate_kbps.clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps);
    }

    /// Ограничить верхний потолок битрейта (например, выбранным пользователем значением на клиенте)
    pub fn set_bitrate_ceiling(&mut self, max_kbps: u32) {
        self.trend = trend::Trend::default();
        self.clean_reports = 0;
        self.config.max_bitrate_kbps = max_kbps.max(self.config.min_bitrate_kbps);
        self.current_bitrate_kbps = self
            .current_bitrate_kbps
            .clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps);
    }

    /// Обновление состояния контроллера при получении телеметрии от клиента
    pub fn update_feedback(&mut self, rtt_us: u32, packet_loss_rate: f32) -> u32 {
        self.update_feedback_with_repairs_at(rtt_us, packet_loss_rate, 0, Instant::now())
    }

    /// Обновление состояния контроллера с учетом пакетов, восстановленных через NACK
    pub fn update_feedback_with_repairs(
        &mut self,
        rtt_us: u32,
        packet_loss_rate: f32,
        nack_repaired_packets: u32,
    ) -> u32 {
        self.update_feedback_with_repairs_at(
            rtt_us,
            packet_loss_rate,
            nack_repaired_packets,
            Instant::now(),
        )
    }

    /// Обновление состояния контроллера с явной монотонной отметкой времени
    pub fn update_feedback_at(&mut self, rtt_us: u32, packet_loss_rate: f32, now: Instant) -> u32 {
        self.update_feedback_with_repairs_at(rtt_us, packet_loss_rate, 0, now)
    }

    /// Обновление состояния контроллера с учетом NACK-восстановлений и монотонной отметкой времени
    pub fn update_feedback_with_repairs_at(
        &mut self,
        rtt_us: u32,
        packet_loss_rate: f32,
        nack_repaired_packets: u32,
        now: Instant,
    ) -> u32 {
        // Оценка числа отправленных пакетов в секунду при ~1250 Б (10 кбит) полезной нагрузки.
        let estimated_sent = (self.current_bitrate_kbps / 10).max(200);
        self.update_feedback_with_packet_stats_at(
            rtt_us,
            packet_loss_rate,
            nack_repaired_packets,
            estimated_sent,
            now,
        )
    }

    /// Обновление состояния контроллера с учетом уникальных NACK-восстановлений и отправленных пакетов за окно
    pub fn update_feedback_with_packet_stats(
        &mut self,
        rtt_us: u32,
        packet_loss_rate: f32,
        nack_repaired_packets: u32,
        sent_packets: u32,
    ) -> u32 {
        self.update_feedback_with_packet_stats_at(
            rtt_us,
            packet_loss_rate,
            nack_repaired_packets,
            sent_packets,
            Instant::now(),
        )
    }

    /// Обновление состояния контроллера с нормировкой NACK по отправленным пакетам и явной отметкой времени
    pub fn update_feedback_with_packet_stats_at(
        &mut self,
        rtt_us: u32,
        packet_loss_rate: f32,
        nack_repaired_packets: u32,
        sent_packets: u32,
        now: Instant,
    ) -> u32 {
        self.apply_report(
            DeliveryReport {
                rtt_us,
                jitter_us: 0,
                loss: packet_loss_rate,
                repaired: nack_repaired_packets,
                sent: sent_packets,
            },
            now,
            DelaySignal::Normal,
        )
    }

    pub fn update_report_at(
        &mut self,
        report: DeliveryReport,
        now: Instant,
        use_trend: bool,
    ) -> DelaySignal {
        let signal = self.trend.observe(
            report,
            now,
            self.min_rtt_us,
            self.config.bufferbloat_threshold_us,
            self.current_bitrate_kbps,
            use_trend,
        );
        if signal == DelaySignal::RouteShift {
            self.min_rtt_us = u32::MAX;
            self.smoothed_rtt_us = 0.;
        }
        self.apply_report(report, now, signal);
        signal
    }

    pub fn can_raise_resolution(&self, now: Instant) -> bool {
        self.trend.can_raise_resolution(now)
    }

    fn apply_report(&mut self, report: DeliveryReport, now: Instant, signal: DelaySignal) -> u32 {
        let DeliveryReport {
            mut rtt_us,
            loss: packet_loss_rate,
            repaired: nack_repaired_packets,
            sent: sent_packets,
            ..
        } = report;
        if matches!(signal, DelaySignal::Stale | DelaySignal::Spike) {
            rtt_us = 0;
        }
        if !packet_loss_rate.is_finite() {
            self.clean_reports = 0;
            self.trend.stable_windows = 0;
            tracing::warn!(
                "[ABR] Игнорируем sample с нечисловым packet_loss_rate: {}",
                packet_loss_rate
            );
            return self.current_bitrate_kbps;
        }
        let raw_loss_rate = packet_loss_rate.clamp(0.0, 1.0);
        let denom = sent_packets.max(200) as f32;
        let repaired_rate = (nack_repaired_packets as f32 / denom).clamp(0.0, 1.0);
        let repair_pressure = nack_repaired_packets >= 4 && repaired_rate > 0.03;
        let loss_pressure = raw_loss_rate > 0.02;
        let active = sent_packets >= 50;
        let old_bitrate = self.current_bitrate_kbps;
        let floor = self.config.min_bitrate_kbps;
        let near_floor = old_bitrate <= floor.saturating_add((floor / 2).min(4_000));
        if near_floor && !repair_pressure && !loss_pressure && rtt_us > 0 {
            self.low_rate_since.get_or_insert(now);
        } else {
            self.low_rate_since = None;
        }

        if rtt_us > 0 {
            if self.min_rtt_us == u32::MAX || rtt_us < self.min_rtt_us {
                self.min_rtt_us = rtt_us;
                self.min_rtt_set_at = now;
                self.candidate_min_rtt_us = rtt_us;
                self.candidate_window_started_at = now;
            } else if now.saturating_duration_since(self.min_rtt_set_at) >= self.min_rtt_window {
                // Promote the accumulated candidate BEFORE starting a new candidate window,
                // so a transient spike exactly on the window boundary cannot wipe it.
                let promoted = self.candidate_min_rtt_us.min(rtt_us);
                let threshold = self
                    .min_rtt_us
                    .saturating_add(self.config.bufferbloat_threshold_us);
                let elevated = promoted > threshold && self.smoothed_rtt_us > threshold as f32;
                let drained = self
                    .low_rate_since
                    .is_some_and(|at| now.saturating_duration_since(at) >= self.min_rtt_window);
                if !loss_pressure && !repair_pressure && (!active || !elevated || drained) {
                    self.min_rtt_us = promoted;
                }
                self.min_rtt_set_at = now;
                self.candidate_min_rtt_us = rtt_us;
                self.candidate_window_started_at = now;
            } else {
                let half_window = self.min_rtt_window / 2;
                if now.saturating_duration_since(self.candidate_window_started_at) >= half_window {
                    self.candidate_min_rtt_us = rtt_us;
                    self.candidate_window_started_at = now;
                } else if rtt_us < self.candidate_min_rtt_us {
                    self.candidate_min_rtt_us = rtt_us;
                }
            }

            // Экспоненциальное скользящее среднее (EWMA, alpha = 0.2)
            if self.smoothed_rtt_us == 0.0 {
                self.smoothed_rtt_us = rtt_us as f32;
            } else {
                self.smoothed_rtt_us = self.smoothed_rtt_us * 0.8 + (rtt_us as f32) * 0.2;
            }
        }

        let smoothed_rtt = self.smoothed_rtt_us.round() as u32;
        let threshold = self
            .min_rtt_us
            .saturating_add(self.config.bufferbloat_threshold_us);
        let is_bufferbloat = smoothed_rtt > threshold;
        let delay_pressure = active
            && ((is_bufferbloat && rtt_us > threshold)
                || matches!(signal, DelaySignal::Rising | DelaySignal::Elevated));
        let mut reduction = if loss_pressure {
            (raw_loss_rate * 2.0).min(0.35)
        } else {
            0.0
        };
        if active && raw_loss_rate > 0.25 {
            self.recovering_capacity = true;
            let delivered = 1.0 - raw_loss_rate;
            reduction = reduction.max((1.0 - 0.9 * delivered).min(0.75));
        }
        if repair_pressure {
            reduction = reduction.max(repaired_rate.min(0.20));
        }
        if !self.previous_backoff && (1..=threshold).contains(&rtt_us) && reduction <= 0.10 {
            reduction *= 0.5;
        }
        let mut target = (old_bitrate as f32 * (1.0 - reduction)) as u32;
        if delay_pressure && !near_floor {
            let backoff = if signal == DelaySignal::Rising && rtt_us <= threshold {
                (old_bitrate / 40).max(1)
            } else {
                (old_bitrate / 10).clamp(1, 2_000)
            };
            target = target.min(old_bitrate.saturating_sub(backoff));
        }

        if raw_loss_rate >= 0.05 {
            self.needs_keyframe |= !self.severe_loss;
            self.severe_loss = true;
        } else if active && !loss_pressure && signal != DelaySignal::Stale {
            self.severe_loss = false;
        }
        self.previous_backoff = loss_pressure || repair_pressure || delay_pressure;
        let estimated_packets = old_bitrate / 10;
        let healthy = signal == DelaySignal::Normal
            && active
            && rtt_us != 0
            && !is_bufferbloat
            && rtt_us <= threshold.saturating_add(self.config.bufferbloat_threshold_us)
            && raw_loss_rate < 0.005
            && repaired_rate < 0.01;
        self.trend.stable_windows = if healthy && rtt_us <= threshold {
            self.trend.stable_windows.saturating_add(1)
        } else {
            0
        };
        let previous_divisor = self.capture_divisor;
        if active && raw_loss_rate >= 0.05 {
            self.capture_divisor = (self.capture_divisor * 2).min(4);
            self.clean_capture_reports = 0;
        } else if healthy && self.capture_divisor > 1 {
            self.clean_capture_reports += 1;
            if self.clean_capture_reports >= 4 {
                self.capture_divisor /= 2;
                self.clean_capture_reports = 0;
            }
        } else {
            self.clean_capture_reports = 0;
        }
        let can_grow = healthy && sent_packets >= estimated_packets / 4;
        if can_grow && rtt_us <= threshold {
            self.clean_reports = self.clean_reports.saturating_add(1);
        } else {
            self.clean_reports = 0;
        }
        if self.previous_backoff {
            self.current_bitrate_kbps = target.max(floor);
        } else if can_grow
            && self.capture_divisor == previous_divisor
            && old_bitrate < self.config.max_bitrate_kbps
        {
            let step = (self.config.max_bitrate_kbps / 20).clamp(1, 1_000);
            let queue_us = smoothed_rtt.saturating_sub(self.min_rtt_us);
            let increment =
                if self.clean_reports < 3 && queue_us > self.config.bufferbloat_threshold_us / 2 {
                    (step / 2).max(1)
                } else if self.clean_reports >= 5 {
                    step.saturating_mul(2).min(old_bitrate / 4).max(step)
                } else {
                    step
                };
            if self.clean_reports >= 8 {
                self.recovering_capacity = false;
            }
            let increment = if self.recovering_capacity {
                increment.min((old_bitrate / 20).max(1))
            } else {
                increment
            };
            self.current_bitrate_kbps = old_bitrate
                .saturating_add(increment)
                .min(self.config.max_bitrate_kbps);
        }
        if old_bitrate != self.current_bitrate_kbps {
            tracing::debug!(
                old_bitrate,
                new_bitrate = self.current_bitrate_kbps,
                loss_pressure,
                repair_pressure,
                delay_pressure,
                smoothed_rtt,
                "ABR"
            );
        }

        self.current_bitrate_kbps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> CongestionController {
        CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: 15_000,
            max_bitrate_kbps: 15_000,
            ..Default::default()
        })
    }

    #[test]
    fn capture_rate_recovers_in_steps_after_heavy_loss() {
        let mut cc = stream();
        for fps in [72, 36, 36] {
            cc.update_feedback(3000, 0.12);
            assert_eq!(cc.capture_fps(144), fps);
            assert_eq!(cc.capture_fps(30), 15);
        }
        for fps in [36, 36, 36, 72, 72, 72, 72, 144] {
            let previous_fps = cc.capture_fps(144);
            let before = cc.current_bitrate_kbps();
            cc.update_feedback(3000, 0.);
            if fps > previous_fps {
                assert_eq!(cc.current_bitrate_kbps(), before);
            }
            assert_eq!(cc.capture_fps(144), fps);
        }
    }

    #[test]
    fn abrupt_capacity_drop_converges_before_the_heartbeat_timeout() {
        let mut cc = CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: 100_000,
            max_bitrate_kbps: 100_000,
            ..Default::default()
        });
        let capacity = 8_000;
        for _ in 0..2 {
            let rate = cc.current_bitrate_kbps();
            let loss = 1.0 - capacity as f32 / rate as f32;
            cc.update_feedback_with_packet_stats(3_000, loss, 0, rate / 10);
        }
        assert!((7_000..=capacity).contains(&cc.current_bitrate_kbps()));
        assert_eq!(cc.capture_fps(144), 36);
        for _ in 0..60 {
            let before = cc.current_bitrate_kbps();
            let loss = (1.0 - capacity as f32 / before as f32).max(0.0);
            let after = cc.update_feedback_with_packet_stats(3000, loss, 0, before / 10);
            assert!(after <= before + before / 20);
            assert!((6_800..=8_500).contains(&after));
        }
        for _ in 0..100 {
            cc.update_feedback(3000, 0.);
        }
        assert_eq!(cc.current_bitrate_kbps(), 100_000);
        assert_eq!(cc.capture_fps(144), 144);
    }

    #[test]
    fn growing_loss_cannot_weaken_backoff_with_repairs() {
        for repairs in [0, 40, 100, 180] {
            let mut previous = 15_000;
            for loss in 0..=1000 {
                let rate = stream().update_feedback_with_packet_stats(
                    5000,
                    loss as f32 / 1000.,
                    repairs,
                    1000,
                );
                assert!(rate <= previous, "{loss} {repairs} {rate} > {previous}");
                previous = rate;
            }
        }
    }

    #[test]
    fn idle_or_missing_feedback_cannot_raise_the_target() {
        let mut cc = stream();
        cc.set_target_bitrate(6000);
        for (rtt, packets) in [(5000, 0), (5000, 49), (5000, 120), (0, 1000)] {
            assert_eq!(
                cc.update_feedback_with_packet_stats(rtt, 0., 0, packets),
                6000
            );
        }
        assert_eq!(
            cc.update_feedback_with_packet_stats(5000, 0., 0, 1000),
            6750
        );
        assert!(cc.update_feedback_with_packet_stats(0, 0.10, 0, 1000) < 6750);
    }

    #[test]
    fn single_spike_recovers_next_report_and_persistent_loss_requests_one_refresh() {
        let mut cc = stream();
        let t = Instant::now();
        for (i, loss, rate, refresh) in [
            (0, 0.05, 14250, true),
            (1, 0., 15000, false),
            (2, 0.05, 14250, true),
            (3, 0.05, 12825, false),
            (4, 0.05, 11542, false),
        ] {
            assert_eq!(
                cc.update_feedback_with_packet_stats_at(
                    5000,
                    loss,
                    0,
                    1000,
                    t + Duration::from_secs(i)
                ),
                rate
            );
            assert_eq!(cc.take_keyframe_request(), refresh);
        }
        for i in 5..=7 {
            cc.update_feedback_with_packet_stats_at(5000, 0., 0, 1000, t + Duration::from_secs(i));
        }
        assert_eq!(cc.current_bitrate_kbps(), 13792);
        for i in 8..=9 {
            cc.update_feedback_with_packet_stats_at(5000, 0., 0, 1000, t + Duration::from_secs(i));
        }
        assert_eq!(cc.current_bitrate_kbps(), 15000);
    }

    #[test]
    fn a_large_rtt_jump_stops_growth_before_the_smoothed_value_catches_up() {
        let mut cc = stream();
        cc.update_feedback(5000, 0.);
        cc.set_target_bitrate(8000);
        assert_eq!(cc.update_feedback(55_000, 0.), 8000);
        assert_eq!(cc.update_feedback(5000, 0.), 8375);
        assert_eq!(cc.update_feedback(5000, 0.), 9125);
    }

    #[test]
    fn a_permanent_route_shift_cannot_pin_a_busy_stream_to_the_floor() {
        let mut cc = stream();
        let t = Instant::now();
        cc.update_feedback_at(5000, 0., t);
        for i in 1..=75 {
            cc.update_feedback_with_packet_stats_at(
                35_000,
                0.,
                0,
                1000,
                t + Duration::from_secs(i),
            );
        }
        assert_eq!(cc.min_rtt_us(), Some(35_000));
        assert_eq!(cc.current_bitrate_kbps(), 15_000);
    }

    #[test]
    fn busy_link_does_not_adopt_queue_delay_as_new_baseline() {
        let mut cc = stream();
        let t = Instant::now();
        cc.update_feedback_at(5000, 0., t);
        for i in 1..=32 {
            let before = cc.current_bitrate_kbps();
            let rate = cc.update_feedback_with_packet_stats_at(
                35_000,
                0.,
                0,
                1000,
                t + Duration::from_secs(i),
            );
            assert!(rate <= before);
            assert_eq!(cc.min_rtt_us(), Some(5000));
        }
        let lowest = cc.current_bitrate_kbps();
        for i in 33..=56 {
            let rate = cc.update_feedback_with_packet_stats_at(
                5000,
                0.,
                0,
                1000,
                t + Duration::from_secs(i),
            );
            assert!(rate >= lowest);
        }
        assert_eq!(cc.current_bitrate_kbps(), 15_000);
    }

    #[test]
    fn test_congestion_controller_reactions() {
        let config = CongestionConfig {
            min_bitrate_kbps: 10_000,
            max_bitrate_kbps: 40_000,
            initial_bitrate_kbps: 20_000,
            bufferbloat_threshold_us: 10_000,
        };

        let mut controller = CongestionController::new(config);
        assert_eq!(controller.current_bitrate_kbps(), 20_000);

        // Стабильный пинг 5 мс без потерь -> плавный рост
        controller.update_feedback(5_000, 0.0);
        assert_eq!(controller.current_bitrate_kbps(), 21_000);

        // Потери 5% -> резкий сброс и запрос ключевого кадра
        controller.update_feedback(5_000, 0.05);
        assert!(controller.current_bitrate_kbps() < 21_000);
        assert!(controller.take_keyframe_request());

        // Одиночный всплеск RTT (25 мс) не сглаживает EWMA выше порога -> ложного bufferbloat нет
        let after_loss = controller.current_bitrate_kbps();
        controller.update_feedback(25_000, 0.0);
        assert!(controller.smoothed_rtt_us() < 15_000);
        assert_eq!(controller.current_bitrate_kbps(), after_loss + 1_000);

        // Устойчивый рост очереди (многократные 25 мс) поднимает smoothed_rtt_us выше 5 + 10 мс -> bufferbloat снижает битрейт
        for _ in 0..5 {
            controller.update_feedback(25_000, 0.0);
        }
        let peak_before_bloat = controller.current_bitrate_kbps();
        controller.update_feedback(25_000, 0.0);
        assert!(controller.smoothed_rtt_us() > 15_000);
        assert!(controller.current_bitrate_kbps() < peak_before_bloat);
    }

    #[test]
    fn test_congestion_controller_respects_ceiling() {
        let config = CongestionConfig {
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 45_000,
            bufferbloat_threshold_us: 15_000,
        };

        let mut controller = CongestionController::new(config);
        controller.set_bitrate_ceiling(35_000);
        assert_eq!(controller.current_bitrate_kbps(), 35_000);

        for _ in 0..10 {
            controller.update_feedback(2_000, 0.0);
        }
        assert_eq!(controller.current_bitrate_kbps(), 35_000);
    }

    #[test]
    fn test_bufferbloat_does_not_oscillate_near_min_bitrate() {
        let config = CongestionConfig {
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 10_000, // В зоне min + 4_000 (<= 12_000)
            bufferbloat_threshold_us: 10_000,
        };

        let mut controller = CongestionController::new(config);
        let t0 = Instant::now();
        // Базовый min_rtt = 5 мс
        controller.update_feedback_at(5_000, 0.0, t0);
        assert_eq!(controller.current_bitrate_kbps(), 11_000);

        // Раскачиваем smoothed_rtt_us выше 15 мс -> устойчивый bufferbloat
        for i in 1..=10 {
            let rate =
                controller.update_feedback_at(30_000, 0.0, t0 + Duration::from_millis(i * 100));
            // Пока smoothed_rtt <= 15 мс битрейт может дорасти максимум до 12_000,
            // но как только is_bufferbloat == true, AIMD не должен поднимать и вызывать осцилляцию
            assert!(rate <= 13_000);
        }
        let steady = controller.current_bitrate_kbps();
        for i in 11..=16 {
            let rate =
                controller.update_feedback_at(30_000, 0.0, t0 + Duration::from_millis(i * 100));
            assert_eq!(
                rate, steady,
                "Bitrate must not oscillate during active bufferbloat near min_bitrate"
            );
        }
    }

    #[test]
    fn test_ignores_non_finite_packet_loss() {
        let config = CongestionConfig {
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 20_000,
            bufferbloat_threshold_us: 15_000,
        };
        let mut controller = CongestionController::new(config);

        assert_eq!(controller.update_feedback(5_000, f32::NAN), 20_000);
        assert_eq!(controller.update_feedback(5_000, f32::INFINITY), 20_000);
        assert_eq!(controller.update_feedback(5_000, f32::NEG_INFINITY), 20_000);
        assert_eq!(controller.smoothed_rtt_us(), 0);
        assert_eq!(controller.min_rtt_us(), None);
    }

    #[test]
    fn test_min_rtt_window_decays_on_route_shift() {
        let config = CongestionConfig {
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 25_000,
            bufferbloat_threshold_us: 10_000,
        };
        let mut controller = CongestionController::new(config);
        let t0 = Instant::now();

        // Исходный маршрут: 5 мс RTT
        controller.update_feedback_at(5_000, 0.0, t0);
        assert_eq!(controller.min_rtt_us(), Some(5_000));

        // Маршрут сменился на 25 мс; через половину окна обновляется candidate, через полное окно — min_rtt_us
        controller.update_feedback_at(25_000, 0.0, t0 + Duration::from_secs(8));
        assert_eq!(controller.min_rtt_us(), Some(5_000));

        controller.update_feedback_at(25_000, 0.0, t0 + DEFAULT_MIN_RTT_WINDOW);
        assert_eq!(controller.min_rtt_us(), Some(25_000));

        // После адаптации min_rtt_us к 25 мс последующие сэмплы 25 мс не считаются bufferbloat -> AIMD растет
        for i in 1..=10 {
            controller.update_feedback_at(
                25_000,
                0.0,
                t0 + DEFAULT_MIN_RTT_WINDOW + Duration::from_millis(i * 100),
            );
        }
        assert!(controller.current_bitrate_kbps() > 25_000);
    }

    #[test]
    fn constrained_link_recovers_in_small_steps() {
        let mut cc = CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: 2_000,
            max_bitrate_kbps: 2_000,
            ..Default::default()
        });
        let reduced = cc.update_feedback(5_000, 0.08);
        assert!((1_000..2_000).contains(&reduced));
        assert_eq!(cc.update_feedback(5_000, 0.0), reduced + 100);
        for _ in 0..20 {
            cc.update_feedback(5_000, 0.0);
        }
        assert_eq!(cc.current_bitrate_kbps(), 2_000);
    }

    #[test]
    fn candidate_min_rtt_is_promoted_before_window_rotation_on_boundary_spike() {
        let mut cc = CongestionController::new(CongestionConfig {
            min_bitrate_kbps: 5_000,
            max_bitrate_kbps: 40_000,
            initial_bitrate_kbps: 20_000,
            bufferbloat_threshold_us: 10_000,
        });
        let t0 = Instant::now();
        cc.update_feedback_at(5_000, 0.0, t0);
        // Second half of the 15s window observes a stable 10 ms candidate RTT.
        cc.update_feedback_at(10_000, 0.0, t0 + Duration::from_millis(7_500));
        cc.update_feedback_at(12_000, 0.0, t0 + Duration::from_secs(12));
        // Exactly at t = 15.0s, a transient 45 ms spike arrives; must promote 10 ms, NOT 45 ms!
        cc.update_feedback_at(45_000, 0.0, t0 + DEFAULT_MIN_RTT_WINDOW);
        assert_eq!(cc.min_rtt_us(), Some(10_000));
    }

    #[test]
    fn nack_repaired_losses_are_normalized_by_sent_packets() {
        let mut cc = CongestionController::new(CongestionConfig {
            min_bitrate_kbps: 5_000,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 45_000,
            bufferbloat_threshold_us: 15_000,
        });
        let t0 = Instant::now();
        // At 45 Mbps (~4000 packets/s), 8-30 repaired packets (< 1%) must NOT drop bitrate or block AIMD.
        let grown = cc.update_feedback_with_packet_stats_at(5_000, 0.0, 20, 4_000, t0);
        assert!(
            grown > 45_000,
            "0.5% repaired should allow AIMD growth, got {grown}"
        );
        assert!(!cc.take_keyframe_request());

        // 1.5% repaired (60 / 4000) holds steady without dropping or growing.
        let held = cc.update_feedback_with_packet_stats_at(
            5_000,
            0.0,
            60,
            4_000,
            t0 + Duration::from_secs(1),
        );
        assert_eq!(held, grown);

        // 5% repaired (200 / 4000) gently backs off without requesting a keyframe.
        let reduced = cc.update_feedback_with_packet_stats_at(
            5_000,
            0.0,
            200,
            4_000,
            t0 + Duration::from_secs(2),
        );
        assert!(reduced < held);
        assert!(reduced >= (held as f32 * 0.90) as u32);
        assert!(!cc.take_keyframe_request());

        // Low packet volume still responds when repair ratio exceeds 3%.
        let mut low_cc = CongestionController::new(CongestionConfig {
            min_bitrate_kbps: 2_000,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 10_000,
            bufferbloat_threshold_us: 15_000,
        });
        let low_reduced = low_cc.update_feedback_with_packet_stats_at(5_000, 0.0, 12, 200, t0);
        assert!(low_reduced < 10_000);
        assert!(!low_cc.take_keyframe_request());
    }
}
