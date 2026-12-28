use super::*;
use crate::{sender::sleep_until, PacedSender};
use core_protocol::{ChannelId, DatagramHeader, FramePacketizer};
use std::{net::UdpSocket as Raw, time::Instant};

const FRAMES: u32 = 60;
const PACKETS: usize = 240;
const AUDIO: u32 = FRAMES * 5;

fn percentile(mut values: Vec<u128>, pct: usize) -> u128 {
    values.sort_unstable();
    values[(values.len() * pct).div_ceil(100) - 1]
}

fn intervals(times: &[Instant]) -> Vec<u128> {
    times
        .windows(2)
        .map(|p| p[1].duration_since(p[0]).as_micros())
        .collect()
}

async fn pair() -> (Control, Control) {
    let mut c = handshake(42, true).unwrap();
    let mut h = handshake(42, false).unwrap();
    let mut wire = [0; 128];
    let mut plain = [0; 128];
    let n = c.write_message(&[], &mut wire).unwrap();
    h.read_message(&wire[..n], &mut plain).unwrap();
    let n = h.write_message(&[], &mut wire).unwrap();
    c.read_message(&wire[..n], &mut plain).unwrap();
    let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
    let client = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
    let addr = host.raw.local_addr().unwrap();
    let from = client.raw.local_addr().unwrap();
    *host.active.write() = Some(Peer::new(from, h).unwrap());
    *client.active.write() = Some(Peer::new(addr, c).unwrap());
    host.activate(from, 7);
    client.activate(addr, 7);
    host.set_outbound_rate(100_000);
    client.set_outbound_rate(3_000);
    (host, client)
}

#[tokio::test]
#[ignore = "timed local UDP measurements, synthetic media only"]
async fn protected_pacing_probe() {
    for (bounded, kib) in [(false, 4096), (true, 4096), (true, 256)] {
        let (host, client) = pair().await;
        let tx = Raw::bind("127.0.0.1:0").unwrap();
        let rx = Raw::bind("127.0.0.1:0").unwrap();
        let target = rx.local_addr().unwrap();
        let sock = socket2::SockRef::from(&tx);
        sock.set_send_buffer_size(kib * 1024).unwrap();
        let actual = sock.send_buffer_size().unwrap();
        socket2::SockRef::from(&rx)
            .set_recv_buffer_size(4 * 1024 * 1024)
            .unwrap();
        let tx = host.media(tx);
        let rx = client.media(rx);
        rx.set_read_timeout(Duration::from_millis(100)).unwrap();
        let sender = PacedSender::new(tx.clone(), 144).with_bounded_bursts(bounded);
        let base = Instant::now() + Duration::from_millis(50);
        let end = base + Duration::from_millis(50 * FRAMES as u64 + 100);
        let receiver = std::thread::spawn(move || {
            let mut audio = vec![];
            let mut late = 0;
            let mut reassembly = crate::FrameReassembler::new(Duration::from_millis(50));
            let mut started = [None; FRAMES as usize];
            let mut recovery = Vec::new();
            let mut received = 0;
            let mut data = [0; 2048];
            while Instant::now() < end {
                if let Ok((n, _)) = rx.recv_from(&mut data) {
                    let (h, _) = DatagramHeader::parse(&data[..n]).unwrap();
                    if matches!(h.get_channel(), Ok(ChannelId::AudioHostToClient)) {
                        audio.push(Instant::now());
                        late += usize::from(
                            Instant::now()
                                > base
                                    + Duration::from_micros(
                                        30_500 + u64::from(h.get_frame_id()) * 10_000,
                                    ),
                        );
                    } else {
                        received += 1;
                        let start =
                            started[h.get_frame_id() as usize].get_or_insert_with(Instant::now);
                        if h.get_packet_index() != 2 || h.is_retransmit() {
                            if let Some(frame) = reassembly.process_packet(&data[..n]).unwrap() {
                                assert!(frame.repaired);
                                recovery.push(start.elapsed().as_micros());
                            }
                        }
                    }
                }
            }
            (audio, received, late, recovery)
        });
        let sound = std::thread::spawn(move || {
            let mut times = vec![];
            for id in 0..AUDIO {
                sleep_until(base + Duration::from_micros(500 + id as u64 * 10_000));
                let h = DatagramHeader::new(7, ChannelId::AudioHostToClient, 0, id, 0, 1, 0, 160);
                let mut packet = [0; DatagramHeader::SIZE + 160];
                packet[..DatagramHeader::SIZE].copy_from_slice(h.as_bytes());
                tx.send_to(&packet, target).unwrap();
                times.push(Instant::now());
            }
            times
        });
        let video = std::thread::spawn(move || {
            let mut idr = vec![];
            let mut repairs = vec![];
            let mut count = 0;
            let payload = vec![1; PACKETS * 1200];
            for id in 0..FRAMES {
                let packets =
                    FramePacketizer::packetize_to_datagrams(7, id, 0, true, &payload, 1200);
                sleep_until(base + Duration::from_millis(id as u64 * 50));
                let start = Instant::now();
                sender.send_frame_packets(id, &packets, target).unwrap();
                idr.push(start.elapsed().as_micros());
                let start = Instant::now();
                count += sender.retransmit_while(
                    id,
                    &[2, 4, 6, 8, 10, 12, 14, 16],
                    target,
                    true,
                    || true,
                );
                repairs.push(start.elapsed().as_micros());
            }
            (idr, repairs, count)
        });
        let addr = host.raw.local_addr().unwrap();
        let mut input = vec![];
        for id in 0..AUDIO {
            sleep_until(base + Duration::from_micros(750 + id as u64 * 10_000));
            let mut buf = [0; 96];
            let start = Instant::now();
            client
                .send_session(7, &id.to_le_bytes(), addr)
                .await
                .unwrap();
            let (n, _) = tokio::time::timeout(Duration::from_secs(1), host.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(buf[..n], id.to_le_bytes());
            input.push(start.elapsed().as_micros());
        }
        let (idr, repairs, count) = video.join().unwrap();
        let times = sound.join().unwrap();
        let (audio, received, late, recovery) = receiver.join().unwrap();
        let traffic = host.set_outbound_rate(100_000);
        println!("bounded={bounded} sndbuf={actual} audio_tx_p99={} audio_rx_p99={} audio_missing={} late30={late} control_p95={} idr_p95={} repair_p95={} media_missing={} recovered={} recovery_p95={} {traffic:?}",
            percentile(intervals(&times),99), percentile(intervals(&audio),99), AUDIO as usize - audio.len(),
            percentile(input,95), percentile(idr,95), percentile(repairs,95), FRAMES as usize * PACKETS + count - received,
            recovery.len(), percentile(recovery,95));
        assert_eq!(traffic.errors, 0);
        assert_eq!(count, FRAMES as usize * 8);
    }
}
