use super::*;
use core_protocol::FramePacketizer;
use core_transport::NackBuffer;
use std::collections::BTreeMap;

#[derive(Default, Debug)]
struct Outcome {
    requests: usize,
    skipped: u32,
    retries: u32,
    max_depth: usize,
    misses: usize,
    late: usize,
    assembled: usize,
    queued: usize,
    refresh: Option<u64>,
    resumed: Option<u64>,
}

fn simulate(fps: u32, rtt: u64, lose_first: bool, history: usize, policy: Option<bool>) -> Outcome {
    let base = Instant::now();
    let mut buffer = NackBuffer::with_capacity(history);
    let mut repair = repair::RepairPolicy::new(fps, policy.unwrap_or(false));
    let mut receiver = FrameReassembler::new(repair.max_age(rtt as u32 * 1000));
    receiver.set_expected_session_id(Some(7));
    let mut order = DecodeOrder::default();
    let raw = RawFrameQueue::new(RAW_FRAME_QUEUE_CAPACITY);
    let mut result = Outcome::default();
    let mut requests = BTreeMap::new();
    let mut incoming = BTreeMap::<u64, Vec<Vec<u8>>>::new();
    let mut sequence = 0u64;
    let mut latest = None;
    let mut need_idr = false;
    let mut force_at = None;
    let half = rtt / 2;
    let rtt_us = rtt as u32 * 1000;
    for ms in 0..800 {
        let now = base + Duration::from_millis(ms);
        if ms == sequence * 1000 / fps as u64 {
            let key = sequence == 0 || force_at.is_some_and(|at| ms >= at);
            if key {
                force_at = None;
            }
            let id = (sequence as u32).wrapping_sub(1);
            let packets =
                FramePacketizer::packetize_to_datagrams(7, id, ms * 1000, key, &[1; 12], 4);
            buffer.begin_frame_at(id, now);
            for (index, packet) in packets.into_iter().enumerate() {
                buffer.buffer_packet_slice(id, index as u16, &packet);
                if id != 0 || index != 1 {
                    incoming.entry(ms + half).or_default().push(packet);
                }
            }
            sequence += 1;
        }
        if let Some(id) = requests.remove(&ms) {
            let packets = buffer.packets_at(id, &[1], now);
            result.max_depth = result.max_depth.max(sequence.saturating_sub(1) as usize);
            result.misses += usize::from(packets.is_empty());
            incoming.entry(ms + half).or_default().extend(packets);
        }
        let pending = order
            .next_expected()
            .is_some_and(|id| receiver.is_frame_pending(id));
        need_idr |= if policy.is_some() {
            repair.expire(now, &mut order, &receiver, rtt_us)
        } else {
            order.expire(
                now,
                decode_order_wait_budget(rtt_us),
                decode_order_missing_budget(fps),
                pending,
            )
        };
        if ms % 5 == 0 {
            let send = |id, missing: Vec<u16>| {
                assert_eq!((id, missing.as_slice()), (0, &[1u16][..]));
                result.requests += 1;
                if !lose_first || result.requests > 1 {
                    requests.insert(ms + half, id);
                }
            };
            if policy.is_some() {
                let feedback = repair::Feedback {
                    latest,
                    rtt_us,
                    ..Default::default()
                };
                need_idr |= repair.poll(now, &order, &mut receiver, feedback, send);
            } else {
                receiver.schedule_nacks(now, latest, Duration::from_millis(rtt), send);
            }
        }
        if need_idr && result.refresh.is_none() {
            result.refresh = Some(ms);
            force_at = Some(ms + half);
        }
        for packet in incoming.remove(&ms).unwrap_or_default() {
            let (header, _) = core_protocol::DatagramHeader::parse(&packet).unwrap();
            let id = header.get_frame_id();
            if latest.is_none_or(|old| core_transport::is_newer_frame(id, old)) {
                latest = Some(id);
            }
            let Some(frame) = receiver.process_packet_at(&packet, now).unwrap() else {
                result.late += usize::from(header.is_retransmit());
                continue;
            };
            result.assembled += usize::from(id == 0);
            need_idr |= order.receive(frame, now, |frame| {
                let repaired = frame.frame_id == 0;
                let broken = raw.push(DecoderInput {
                    frame,
                    recovery_epoch: 0,
                    recycle: None,
                });
                if !broken {
                    let arrived = raw.pop_blocking().unwrap();
                    result.queued += usize::from(repaired);
                    if arrived.frame.frame_id != u32::MAX {
                        result.resumed.get_or_insert(ms);
                    }
                }
                broken
            });
            if let Some(last) = order.last {
                receiver.delivered_through(last);
            }
        }
        if result.resumed.is_some() && requests.is_empty() {
            break;
        }
    }
    let stats = receiver.take_repair_stats();
    result.skipped = stats.skipped;
    result.retries = stats.retries;
    assert_eq!(stats.unique, u32::from(result.requests != 0));
    assert_eq!(stats.assembled as usize, result.assembled);
    assert_eq!(
        raw.repaired_inputs.load(Ordering::Relaxed) as usize,
        result.queued
    );
    result
}

#[test]
fn repair_v2_baseline() {
    for fps in [60, 120, 144] {
        for rtt in [10, 30, 50, 80, 150, 240] {
            let result = simulate(fps, rtt, false, 8, None);
            println!("v2 fps={fps} rtt={rtt} {result:?}");
            assert!(result.resumed.is_some());
            assert_eq!(result.queued, usize::from(rtt < 50));
            assert_eq!(result.requests == 0, rtt >= 50);
        }
    }
    assert_eq!(simulate(60, 10, true, 8, None).queued, 1);
    assert_eq!(simulate(60, 30, false, 1, None).misses, 1);
}

#[test]
fn repair_matrix() {
    for fps in [60, 120, 144] {
        for rtt in [10, 30, 50, 80, 150, 240] {
            let original = simulate(fps, rtt, false, 8, None);
            for extended in [false, true] {
                let result = simulate(fps, rtt, false, 8, Some(extended));
                println!("fps={fps} rtt={rtt} extended={extended} {result:?}");
                assert!(result.resumed.unwrap() <= original.resumed.unwrap());
                let useful = rtt < 50 || extended && fps == 60 && rtt <= 80;
                assert_eq!(result.queued, usize::from(useful));
                assert_eq!(result.requests, usize::from(useful));
                assert_eq!(result.skipped, u32::from(!useful));
                assert_eq!(result.misses + result.late, 0);
                assert_eq!(result.refresh.is_some(), !useful);
            }
        }
    }
}

#[test]
fn repair_retries_only_if_there_is_time_and_history() {
    let retry = simulate(60, 10, true, 8, Some(false));
    assert_eq!((retry.requests, retry.retries, retry.queued), (2, 1, 1));
    let expired = simulate(60, 30, true, 8, Some(false));
    assert_eq!(
        (expired.requests, expired.retries, expired.queued),
        (1, 0, 0)
    );
    assert!(expired.refresh.is_some());
    let long = simulate(60, 80, false, 8, Some(true));
    let depth = long.max_depth;
    assert!(depth > 1 && depth <= 8);
    assert_eq!(simulate(60, 80, false, depth - 1, Some(true)).misses, 1);
    assert_eq!(simulate(60, 80, false, depth, Some(true)).queued, 1);
}

#[test]
fn repair_does_not_spend_requests_on_an_orphan_reference_after_reset() {
    let start = Instant::now();
    let mut policy = repair::RepairPolicy::new(60, false);
    let mut receiver = FrameReassembler::new(policy.max_age(10_000));
    let packets = FramePacketizer::packetize_to_datagrams(7, 2, 1, false, &[1; 16], 8);
    receiver.process_packet_at(&packets[0], start).unwrap();
    assert!(policy.poll(
        start + Duration::from_millis(12),
        &DecodeOrder::default(),
        &mut receiver,
        repair::Feedback::default(),
        |_, _| panic!("no usable reference chain")
    ));
}

#[test]
fn jitter_after_a_stall_still_allows_a_timely_lan_repair() {
    let start = Instant::now();
    let mut policy = repair::RepairPolicy::new(144, false);
    let mut receiver = FrameReassembler::new(policy.max_age(3000));
    let packets = FramePacketizer::packetize_to_datagrams(7, 2, 1, true, &[1; 16], 8);
    receiver.process_packet_at(&packets[0], start).unwrap();
    let mut requests = Vec::new();
    let refresh = policy.poll(
        start + Duration::from_millis(6),
        &DecodeOrder::default(),
        &mut receiver,
        repair::Feedback {
            latest: Some(3),
            rtt_us: 3000,
            jitter_us: 181000,
            decode_us: 8000,
        },
        |id, indices| requests.push((id, indices)),
    );
    assert!(!refresh);
    assert_eq!(requests, vec![(2, vec![1])]);
    assert!(receiver
        .process_packet_at(&packets[1], start + Duration::from_millis(9))
        .unwrap()
        .is_some());
}

#[test]
fn repair_limits_include_jitter_queue_and_decoder() {
    let start = Instant::now();
    let packet = FramePacketizer::packetize_to_datagrams(7, 2, 1, true, &[1; 16], 8);
    for (jitter_us, decode_us, pending, skip) in [
        (0, 2_000, 0, false),
        (10_000, 5_000, 0, true),
        (0, 2_000, 5, true),
    ] {
        let mut policy = repair::RepairPolicy::new(60, false);
        let mut receiver = FrameReassembler::new(policy.max_age(30_000));
        receiver.process_packet_at(&packet[0], start).unwrap();
        let order = DecodeOrder {
            pending: vec![(Default::default(), start); pending],
            ..Default::default()
        };
        let mut sent = 0;
        let refresh = policy.poll(
            start + Duration::from_millis(5),
            &order,
            &mut receiver,
            repair::Feedback {
                latest: Some(3),
                rtt_us: 30_000,
                jitter_us,
                decode_us,
            },
            |_, _| sent += 1,
        );
        assert_eq!(refresh, skip);
        assert_eq!(sent, usize::from(!skip));
    }
}

#[test]
fn repair_missing_frame_has_no_indices_and_old_epoch_cannot_reach_decoder() {
    let now = Instant::now();
    let mut receiver = FrameReassembler::new(Duration::from_millis(50));
    let mut policy = repair::RepairPolicy::new(60, true);
    let mut order = DecodeOrder::default();
    for id in [1, 3] {
        let packet = FramePacketizer::packetize_to_datagrams(7, id, 0, id == 1, &[1; 4], 4);
        let frame = receiver
            .process_packet_at(&packet[0], now)
            .unwrap()
            .unwrap();
        assert!(!order.receive(frame, now, |_| false));
    }
    assert!(!policy.poll(
        now,
        &order,
        &mut receiver,
        repair::Feedback::default(),
        |_, _| panic!("whole frame has no known fragment indices")
    ));
    assert!(policy.expire(
        now + Duration::from_millis(17),
        &mut order,
        &receiver,
        80_000
    ));
    let raw = RawFrameQueue::new(2);
    for epoch in [0, 1] {
        raw.generation.store(epoch, Ordering::Release);
        raw.push(DecoderInput {
            frame: Default::default(),
            recovery_epoch: epoch,
            recycle: None,
        });
    }
    assert_eq!(raw.pop_blocking().unwrap().recovery_epoch, 1);
}
