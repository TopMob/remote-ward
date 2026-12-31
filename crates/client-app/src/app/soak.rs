use super::{health, resolution::AdaptiveResolution, Heartbeat, Recovery, Status};
use crate::launcher::NetworkSample;
use core_protocol::StreamSize;
use core_transport::congestion::{CongestionConfig, CongestionController};
use host_server::audio::Playback;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const HOURS: u64 = 2;

#[test]
#[ignore = "two virtual hours per output clock with 5 ms WASAPI scheduling"]
fn playback_soak() {
    for (rate, faster) in [(44_100u32, true), (48_000, false)] {
        let start = Instant::now();
        let mut player = Playback::default();
        let mut pcm = VecDeque::from(vec![0; 3840]);
        let capacity = rate * 60 / 1000;
        let mut padding = player.render(&mut pcm, capacity, 0, rate, start);
        let mut consumed = 0;
        let mut delayed = false;
        for tick in 1..=HOURS * 3600 * 200 {
            let at = start + Duration::from_millis(tick * 5);
            let scaled = tick * u64::from(rate) * if faster { 10_001 } else { 9_999 };
            let total = scaled / 2_000_000;
            let drain = (total - consumed) as u32;
            consumed = total;
            padding = padding.saturating_sub(drain);
            if tick % 2 == 0 || delayed {
                delayed = tick % 1000 == 0;
                if !delayed {
                    pcm.extend([0; 1920]);
                }
            }
            padding += player.render(&mut pcm, capacity - padding, padding, rate, at);
            assert!(padding <= capacity);
            assert!(pcm.len() <= 1920 * 6);
            assert!(padding <= rate / 25);
            assert_eq!(player.underruns, 0, "rate={rate} tick={tick}");
        }
    }
}

#[test]
fn link_soak_recovers_both_profiles_after_repeated_bursts() {
    for (fps, ceiling) in [(60, 45_000), (144, 100_000)] {
        let start = Instant::now();
        let mut hb = Heartbeat::new(start);
        let mut recovery = Recovery::new(start);
        recovery.present(0, start);
        let mut cc = CongestionController::new(CongestionConfig {
            initial_bitrate_kbps: 25_000,
            max_bitrate_kbps: ceiling,
            ..Default::default()
        });
        let mut adaptive = AdaptiveResolution::new(StreamSize::Native);
        let mut outages = 0;
        for second in 1..=HOURS * 3600 {
            let at = start + Duration::from_secs(second);
            let phase = second % 300;
            let blackout = (10..14).contains(&phase);
            let mut ping = hb.ping(at);
            let mut reply = at + Duration::from_millis(4);
            if second % 17 == 0 || blackout {
                ping = hb.retry(ping, at + health::PING_INTERVAL / 2).unwrap();
                reply += health::PING_INTERVAL / 2;
            }
            if !blackout {
                assert_eq!(hb.pong(ping.0, ping.1, reply), Some(4000));
            }
            let previous = recovery.status();
            let status = recovery.tick(reply, hb.last_pong());
            assert_ne!(status, Status::Expired);
            if previous != status && status == Status::Unreachable {
                assert!(blackout);
                outages += 1;
            }
            if blackout {
                continue;
            }
            recovery.present(recovery.epoch(), reply);
            assert_eq!(recovery.status(), Status::Live);
            let loss = if (20..24).contains(&phase) { 0.12 } else { 0. };
            let sample = NetworkSample {
                expected: (cc.current_bitrate_kbps() / 10).into(),
                presented: cc.capture_fps(fps),
                ..Default::default()
            };
            let rtt = hb.take_feedback(reply);
            let rate = cc.update_feedback_with_packet_stats_at(
                rtt,
                loss,
                0,
                sample.expected as u32,
                reply,
            );
            let size = adaptive.observe(&sample, loss, rtt);
            assert!(rate <= ceiling);
            assert!(cc.capture_fps(fps) <= fps);
            if phase == 23 {
                assert_eq!(size, StreamSize::P720);
                assert!(rate < ceiling);
                assert!(cc.capture_fps(fps) < fps);
            }
            if phase == 299 {
                assert_eq!(size, StreamSize::Native);
                assert_eq!(rate, ceiling);
                assert_eq!(cc.capture_fps(fps), fps);
            }
        }
        assert_eq!(outages, HOURS * 12);
    }
}
