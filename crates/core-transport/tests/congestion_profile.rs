use core_transport::congestion::{DelaySignal, DeliveryReport};
use core_transport::{CongestionConfig, CongestionController};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Profile {
    trend: bool,
    utilization_percent: f64,
    queue_ms: f64,
    recovery_s: f64,
    runs: u32,
}

impl Profile {
    fn measure(&mut self, ceiling: u32, capacity: u32, duration: u64, buffer_ms: u32) {
        let mut cc = CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: ceiling,
            max_bitrate_kbps: ceiling,
            ..Default::default()
        });
        let start = Instant::now();
        cc.update_report_at(report(5000, ceiling), start, self.trend);
        let mut queued_kbits = 0;
        let mut delivered_kbits = 0;
        let mut total_queue_ms = 0;
        for second in 1..=duration + 90 {
            let link = if second <= duration {
                capacity
            } else {
                ceiling
            };
            let target = cc.current_bitrate_kbps();
            let available = queued_kbits + target;
            let backlog = available.saturating_sub(link);
            queued_kbits = backlog.min(link * buffer_ms / 1000);
            let lost = backlog - queued_kbits;
            let delay_ms = queued_kbits * 1000 / link;
            cc.update_report_at(
                DeliveryReport {
                    loss: lost as f32 / target as f32,
                    ..report(5000 + delay_ms * 1000, target)
                },
                start + Duration::from_secs(second),
                self.trend,
            );
            let next = cc.current_bitrate_kbps();
            assert!((core_protocol::MIN_VIDEO_KBPS..=ceiling).contains(&next));
            if second <= duration {
                delivered_kbits += available.min(link);
                total_queue_ms += delay_ms;
            } else if next == ceiling {
                self.runs += 1;
                self.utilization_percent +=
                    100. * f64::from(delivered_kbits) / f64::from(capacity) / duration as f64;
                self.queue_ms += f64::from(total_queue_ms) / duration as f64;
                self.recovery_s += (second - duration) as f64;
                return;
            }
        }
        panic!("No recovery for {ceiling} → {capacity} → {ceiling} after {duration}s with {buffer_ms}ms queue");
    }
}

#[test]
fn one_second_feedback_across_capacity_changes() {
    for trend in [false, true] {
        for buffer_ms in [20, 100, 250] {
            let mut p = Profile {
                trend,
                ..Default::default()
            };
            for ceiling in [8000, 15000, 30000, 50000] {
                for percent in (20..=90).step_by(10) {
                    for duration in [12, 20, 40, 60] {
                        p.measure(ceiling, ceiling * percent / 100, duration, buffer_ms);
                    }
                }
            }
            assert_eq!(p.runs, 128);
            let n = f64::from(p.runs);
            println!("trend={trend} buffer_ms={buffer_ms} utilization_percent={:.2} mean_queue_ms={:.2} mean_recovery_s={:.2}",
            p.utilization_percent / n, p.queue_ms / n, p.recovery_s / n);
        }
    }
}

fn report(rtt_us: u32, rate: u32) -> DeliveryReport {
    DeliveryReport {
        rtt_us,
        jitter_us: 0,
        loss: 0.,
        repaired: 0,
        sent: rate / 10,
    }
}

#[test]
fn stale_stats_and_inactive_windows_break_trends_and_cannot_raise_quality() {
    let start = Instant::now();
    for trend in [false, true] {
        let mut cc = CongestionController::new(Default::default());
        for second in 0..3 {
            cc.update_report_at(
                report(5000, 25_000),
                start + Duration::from_secs(second),
                trend,
            );
        }
        assert!(cc.can_raise_resolution(start + Duration::from_secs(3)));
        assert!(!cc.can_raise_resolution(start + Duration::from_secs(4)));
        let before = cc.current_bitrate_kbps();
        for (ms, rtt) in [(4000, 9000), (4060, 13000), (5060, 0)] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(
                cc.update_report_at(report(rtt, before), now, trend),
                DelaySignal::Stale
            );
            assert!(!cc.can_raise_resolution(now));
            assert_eq!(cc.current_bitrate_kbps(), before);
        }
        cc.update_report_at(report(13000, 0), start + Duration::from_secs(6), trend);
        assert_eq!(cc.current_bitrate_kbps(), before);
        cc.update_report_at(
            DeliveryReport {
                loss: 0.1,
                ..report(0, before)
            },
            start + Duration::from_secs(7),
            trend,
        );
        assert!(cc.current_bitrate_kbps() < before);
        assert!(cc.take_keyframe_request());
    }
}

#[test]
fn a_single_spike_does_not_cut_a_stable_stream_or_raise_resolution() {
    let start = Instant::now();
    let mut cc = CongestionController::new(Default::default());
    for (second, rtt) in [5_000, 5_000, 5_000, 115_000, 5_000]
        .into_iter()
        .enumerate()
    {
        let now = start + Duration::from_secs(second as u64);
        let signal = cc.update_report_at(report(rtt, 1000), now, true);
        assert_eq!(signal == DelaySignal::Spike, second == 3);
        assert_eq!(cc.can_raise_resolution(now), second == 2);
        assert_eq!(cc.current_bitrate_kbps(), 25_000);
        assert_eq!(cc.smoothed_rtt_us(), 5_000);
    }
}

#[test]
fn stable_route_after_backoff_requires_quiet_plateau() {
    for jitter_us in [0, 35_000] {
        let mut cc = CongestionController::new(Default::default());
        let start = Instant::now();
        for second in 0..=7 {
            let rtt = if second == 0 { 5_000 } else { 65_000 };
            cc.update_report_at(
                DeliveryReport {
                    jitter_us,
                    ..report(rtt, 25_000)
                },
                start + Duration::from_secs(second),
                true,
            );
        }
        assert_eq!(
            cc.min_rtt_us(),
            Some(if jitter_us == 0 { 65_000 } else { 5_000 })
        );
    }
}

#[test]
fn four_hours_of_route_changes_and_loss_bursts() {
    for trend in [false, true] {
        const CEILING: u32 = 15_000;
        let mut cc = CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: CEILING,
            max_bitrate_kbps: CEILING,
            ..Default::default()
        });
        let mut now = Instant::now();
        let mut worst_recovery = 0;
        for cycle in 0..120 {
            let base = if cycle % 2 == 0 { 5_000 } else { 65_000 };
            let mut recovered = None;
            for second in 0..120 {
                now += Duration::from_secs(1);
                let before = cc.current_bitrate_kbps();
                let sent = before / 10;
                let (rtt, loss, repairs, packets) = match second {
                    0..=2 => (20_000 + second * 30_000, 0.05, 0, sent),
                    3..=5 => (80_000, 0.10, 0, sent),
                    6..=8 => (0, 0., 0, sent),
                    9..=11 => (base, 0., 0, 0),
                    12..=14 => (base, 0., sent / 10, sent),
                    _ => (base, 0., 0, sent),
                };
                cc.update_report_at(
                    DeliveryReport {
                        rtt_us: rtt,
                        jitter_us: 0,
                        loss,
                        repaired: repairs,
                        sent: packets,
                    },
                    now,
                    trend,
                );
                let next = cc.current_bitrate_kbps();
                assert!((core_protocol::MIN_VIDEO_KBPS..=CEILING).contains(&next));
                assert_eq!(cc.take_keyframe_request(), second == 0);
                match second {
                    0..=5 | 12..=14 => {
                        assert!(next < before || next == core_protocol::MIN_VIDEO_KBPS)
                    }
                    6..=11 => assert_eq!(next, before),
                    _ if next == CEILING => {
                        recovered.get_or_insert(second - 14);
                    }
                    _ => {}
                }
            }
            assert_eq!(cc.min_rtt_us(), Some(base), "cycle {cycle}");
            assert_eq!(cc.current_bitrate_kbps(), CEILING, "cycle {cycle}");
            worst_recovery = worst_recovery.max(recovered.unwrap());
        }
        println!("trend={trend} cycles=120 reports=14400 worst_recovery_s={worst_recovery}");
    }
}
