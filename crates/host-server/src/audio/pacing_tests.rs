use super::*;
use core_transport::pacer::{PacketPacer, BURST_BYTES, BURST_GAP, BURST_TIME};

fn video(fps: u32, bounded: bool) -> (Vec<u64>, usize) {
    let mut schedule = PacketPacer::default().calculate_burst_schedule(240, fps);
    if bounded {
        schedule = schedule.bounded(240, 1264, usize::MAX);
    }
    let mut times = Vec::new();
    let mut elapsed = Duration::ZERO;
    let mut peak = 0;
    while times.len() < 240 {
        let start = elapsed;
        let mut bytes = 0;
        for _ in 0..schedule.burst_size.min(240 - times.len()) {
            if bounded && elapsed - start >= BURST_TIME {
                break;
            }
            elapsed += Duration::from_micros(12);
            times.push(elapsed.as_micros() as u64);
            bytes += 1264;
        }
        peak = peak.max(bytes);
        if times.len() < 240 {
            elapsed = elapsed.max(schedule.next(times.len(), elapsed, bounded));
        }
    }
    for i in 0..8 {
        if bounded && i == 4 {
            elapsed += BURST_GAP;
        }
        elapsed += Duration::from_micros(12);
        times.push(elapsed.as_micros() as u64);
    }
    (times, peak)
}

fn playout(times: &[u64], packets: &[Vec<u8>]) -> (u32, u32) {
    let start = Instant::now();
    let mut speaker = Playback::default();
    let mut queue = VecDeque::new();
    let mut rx = AudioRx::default();
    let mut padding = 0u32;
    let mut i = 0;
    for ms in 0..1000 {
        let now = start + Duration::from_millis(ms);
        while i < times.len() && times[i] <= ms * 1000 {
            let (h, data) = DatagramHeader::parse(&packets[i]).unwrap();
            rx.receive_at(h, data, now, |pcm| queue.extend(pcm));
            i += 1;
        }
        rx.flush_due(now, |pcm| queue.extend(pcm));
        padding = padding.saturating_sub(48);
        padding += speaker.render(&mut queue, 1440 - padding, padding, 48_000, now);
    }
    (rx.concealed, speaker.underruns)
}

#[test]
fn paced_idr_audio_link() {
    let mut tx = AudioTx::default();
    let mut packets = vec![];
    for i in 0..100 {
        tx.send(
            7,
            ChannelId::AudioHostToClient,
            i * 10_000,
            &[0; 1920],
            |p| packets.push(p.to_vec()),
        );
    }
    assert_eq!(packets.len(), 100);
    for mbps in [1000u64, 100] {
        for fps in [60, 120, 144] {
            let mut previous = (u64::MAX, u32::MAX);
            for bounded in [false, true] {
                let (times, peak) = video(fps, bounded);
                let mut gaps = vec![];
                let mut max_queue = 0;
                let mut plc = 0;
                let mut underruns = 0;
                for phase in 0..10 {
                    let mut events = vec![];
                    for id in 1..19 {
                        events.extend(times.iter().map(|t| (id * 50_000 + t, 1264u64, false)));
                    }
                    for i in 0..100 {
                        events.push((phase * 1000 + i * 10_000, 224, true));
                    }
                    events.sort_unstable();
                    let mut free = 0u64;
                    let mut arrivals = vec![];
                    for (at, bytes, audio) in events {
                        free = free.max(at) + (bytes * 8).div_ceil(mbps);
                        max_queue = max_queue.max(free - at);
                        if audio {
                            arrivals.push(free);
                        }
                    }
                    gaps.extend(arrivals.windows(2).map(|p| p[1] - p[0]));
                    let (concealed, empty) = playout(&arrivals, &packets);
                    plc += concealed;
                    underruns += empty;
                }
                gaps.sort_unstable();
                let p99 = gaps[(gaps.len() * 99).div_ceil(100) - 1];
                println!("mbps={mbps} fps={fps} bounded={bounded} batch={peak} queue_us={max_queue} audio_p99_us={p99} plc={plc} underruns={underruns}");
                assert_eq!(plc, 0);
                if mbps == 1000 {
                    assert_eq!(underruns, 0);
                    assert!(p99 <= 10_000 + (1264u64 * 8).div_ceil(mbps));
                }
                if bounded {
                    assert!(peak <= BURST_BYTES);
                    assert!(underruns <= previous.1);
                    if mbps == 100 {
                        assert!(p99 <= previous.0);
                    }
                }
                previous = (p99, underruns);
            }
        }
    }
}
