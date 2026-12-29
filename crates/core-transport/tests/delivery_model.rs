use core_transport::congestion::{DelaySignal, DeliveryReport};
use core_transport::{is_newer_frame, CongestionConfig, CongestionController};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const STEP_US: u64 = 100_000;
const LIMIT: u32 = 15_000;

#[derive(Clone, Copy)]
struct Interval {
    first: u32,
    last: u32,
    arrival_gap_us: u32,
}

#[derive(Default)]
struct DeliveryModel {
    sent: [Option<(u32, u64)>; 16],
    previous: Option<(u32, u64)>,
    accepted: Option<u32>,
    rising: bool,
}

impl DeliveryModel {
    fn send(&mut self, sequence: u32, at: u64, retry: bool) {
        self.sent[sequence as usize % 16] = (!retry).then_some((sequence, at));
    }

    fn receive(&mut self, sequence: u32, at: u64) -> Option<Interval> {
        let Some((first, start)) = self.previous else {
            self.previous = Some((sequence, at));
            return None;
        };
        let gap = at.saturating_sub(start);
        if !is_newer_frame(sequence, first) || gap < STEP_US {
            return None;
        }
        self.previous = Some((sequence, at));
        (gap <= 5 * STEP_US).then_some(Interval {
            first,
            last: sequence,
            arrival_gap_us: gap as u32,
        })
    }

    fn estimate(&mut self, interval: Interval, now: u64) -> Option<u32> {
        let Interval {
            first,
            last,
            arrival_gap_us,
        } = interval;
        if !is_newer_frame(last, first)
            || self.accepted.is_some_and(|seq| !is_newer_frame(last, seq))
            || !(STEP_US..=5 * STEP_US).contains(&u64::from(arrival_gap_us))
        {
            return None;
        }
        let time = |seq| {
            self.sent[seq as usize % 16]
                .filter(|&(id, _)| id == seq)
                .map(|(_, t)| t)
        };
        let end = time(last)?;
        let gap = end.checked_sub(time(first)?)?;
        if now.checked_sub(end)? > 5 * STEP_US || !(STEP_US..=5 * STEP_US).contains(&gap) {
            return None;
        }
        let consecutive = self.accepted == Some(first);
        self.accepted = Some(last);
        let growing = u64::from(arrival_gap_us) > gap + 3_000;
        let confirmed = growing && self.rising && consecutive;
        self.rising = growing;
        confirmed.then(|| (gap * 1000 / u64::from(arrival_gap_us)) as u32)
    }
}

#[test]
fn relative_intervals_survive_wrap_and_reject_reorder_retries_and_expired_history() {
    let mut model = DeliveryModel::default();
    let mut reports = Vec::new();
    for i in 0..8 {
        let seq = (u32::MAX - 1).wrapping_add(i);
        model.send(seq, u64::from(i) * STEP_US, i == 6);
        if let Some(record) = model.receive(seq, 9_000_000 + u64::from(i) * 110_000) {
            reports.push(record);
        }
    }
    assert!(model.receive(1, 10_000_000).is_none());
    assert!(model.estimate(reports[0], 150_000).is_none());
    assert_eq!(model.estimate(reports[1], 250_000), Some(909));
    assert!(model.estimate(reports[1], 260_000).is_none());
    assert!(model.estimate(reports[3], 450_000).is_none());
    assert!(model.estimate(reports[2], 460_000).is_none());
    assert_eq!(model.estimate(reports[4], 550_000), Some(909));
    assert!(model.estimate(reports[5], 650_000).is_none());
    assert!(model.estimate(reports[6], 750_000).is_none());
    model.send(5, 700_000, false);
    assert!(model.estimate(reports[6], 1_300_000).is_none());
    model.send(20, 2_200_000, false);
    assert!(model.estimate(reports[6], 800_000).is_none());
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Policy {
    Legacy,
    Trend,
    Intervals,
}

#[derive(Default)]
struct Totals {
    queue_us: u64,
    delivered_bits: u64,
    lost_bits: u64,
    above_50_ms: u32,
    early: u32,
    reports: u32,
}

fn simulate(policy: Policy, capacity: u32) -> Totals {
    let start = Instant::now();
    let mut cc = CongestionController::new(CongestionConfig {
        initial_bitrate_kbps: LIMIT,
        max_bitrate_kbps: LIMIT,
        ..Default::default()
    });
    let mut model = DeliveryModel::default();
    let mut pending = VecDeque::new();
    let mut totals = Totals::default();
    let mut queue = 0u64;
    let mut sequence = 0u32;
    for second in 0..14_400 {
        let phase = second % 120;
        let link = if (10..70).contains(&phase) {
            capacity
        } else {
            LIMIT
        };
        let mut sent = 0;
        let mut lost = 0;
        let mut reduced = false;
        let mut delay_us = 0;
        for i in 0..10 {
            let at = (second * 10 + i) * STEP_US;
            let offered = u64::from(cc.current_bitrate_kbps()) * 100;
            let service = u64::from(link) * 100;
            sent += offered;
            totals.delivered_bits += (queue + offered).min(service);
            let backlog = (queue + offered).saturating_sub(service);
            queue = backlog.min(service);
            lost += backlog - queue;
            delay_us = queue * STEP_US / service;
            totals.queue_us += delay_us;
            totals.above_50_ms += u32::from(delay_us > 50_000);
            if policy == Policy::Intervals {
                model.send(sequence, at, false);
                if let Some(report) = model.receive(sequence, 9_000_000 + at + delay_us) {
                    totals.reports += 1;
                    if totals.reports % 23 != 0 {
                        pending.push_back((at + 10_000 + delay_us, report));
                    }
                }
                sequence = sequence.wrapping_add(1);
                while pending.front().is_some_and(|&(due, _)| due <= at) {
                    let (_, report) = pending.pop_front().unwrap();
                    if let Some(ratio) = model.estimate(report, at) {
                        if !reduced {
                            cc.set_target_bitrate(
                                cc.current_bitrate_kbps() * ratio.max(800) / 1000,
                            );
                            reduced = true;
                        }
                    }
                }
                assert!(pending.len() <= 3);
            }
        }
        totals.lost_bits += lost;
        let previous = cc.current_bitrate_kbps();
        let signal = cc.update_report_at(
            DeliveryReport {
                rtt_us: 10_000 + delay_us as u32,
                jitter_us: 0,
                loss: lost as f32 / sent as f32,
                sent: (sent / 10_000) as u32,
                repaired: 0,
            },
            start + Duration::from_secs(second + 1),
            policy != Policy::Legacy,
        );
        if signal == DelaySignal::Rising && lost == 0 {
            totals.early += 1;
        }
        if reduced && cc.current_bitrate_kbps() > previous {
            cc.set_target_bitrate(previous);
        }
        assert!((core_protocol::MIN_VIDEO_KBPS..=LIMIT).contains(&cc.current_bitrate_kbps()));
    }
    assert_eq!(cc.current_bitrate_kbps(), LIMIT);
    println!("{policy:?} link={capacity} mean_ms={:.3} delivered_kbps={:.1} lost_kbits={} over50={} early={} extra_reports={}",
        totals.queue_us as f64 / 144_000_000., totals.delivered_bits as f64 / 14_400_000.,
        totals.lost_bits/1000, totals.above_50_ms, totals.early, totals.reports);
    totals
}

#[test]
fn four_hour_queue_comparison() {
    for capacity in [14_940, 13_500, 7_500] {
        let legacy = simulate(Policy::Legacy, capacity);
        let trend = simulate(Policy::Trend, capacity);
        let intervals = simulate(Policy::Intervals, capacity);
        assert!((1..=144_000).contains(&intervals.reports));
        assert!(trend.queue_us < legacy.queue_us);
        assert!(trend.delivered_bits * 100 >= legacy.delivered_bits * 99);
        assert!(trend.lost_bits <= legacy.lost_bits);
        if capacity == 14_940 {
            assert!(trend.early >= 120);
        } else {
            assert!(intervals.above_50_ms < trend.above_50_ms);
        }
    }
}
