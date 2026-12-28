use super::*;
use core_protocol::FramePacketizer;
use core_transport::NackBuffer;
use std::collections::BTreeMap;

#[derive(Default, Debug)]
struct Outcome {
    requests: usize,
    misses: usize,
    late: usize,
    assembled: usize,
    queued: usize,
    refresh: Option<u64>,
    resumed: Option<u64>,
}

fn simulate(fps: u32, rtt: u64, lose_first: bool, history: usize) -> Outcome {
    let base = Instant::now();
    let mut buffer = NackBuffer::with_capacity(history);
    let mut receiver = FrameReassembler::new(Duration::from_millis(50));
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
            result.misses += usize::from(packets.is_empty());
            incoming.entry(ms + half).or_default().extend(packets);
        }
        let pending = order
            .next_expected()
            .is_some_and(|id| receiver.is_frame_pending(id));
        need_idr |= order.expire(
            now,
            decode_order_wait_budget(rtt_us),
            decode_order_missing_budget(fps),
            pending,
        );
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
        if ms % 5 == 0 {
            receiver.schedule_nacks(now, latest, Duration::from_millis(rtt), |id, missing| {
                assert_eq!((id, missing.as_slice()), (0, &[1u16][..]));
                result.requests += 1;
                if !lose_first || result.requests > 1 {
                    requests.insert(ms + half, id);
                }
            });
        }
        if need_idr && result.refresh.is_none() {
            result.refresh = Some(ms);
            force_at = Some(ms + half);
        }
        if result.resumed.is_some() && requests.is_empty() {
            break;
        }
    }
    result
}

#[test]
fn repair_v2_baseline() {
    for fps in [60, 120, 144] {
        for rtt in [10, 30, 50, 80, 150, 240] {
            let result = simulate(fps, rtt, false, 8);
            println!("v2 fps={fps} rtt={rtt} {result:?}");
            assert!(result.resumed.is_some());
            assert_eq!(result.queued, usize::from(rtt < 50));
            assert_eq!(result.requests == 0, rtt >= 50);
        }
    }
    assert_eq!(simulate(60, 10, true, 8).queued, 1);
    assert_eq!(simulate(60, 30, false, 1).misses, 1);
}
