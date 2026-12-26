use super::Sound;
use core_protocol::DatagramHeader;
use host_server::audio::{AudioRx, MAX_OPUS_PACKET_BYTES};
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CAPACITY: usize = 10;
const MAX_AGE: Duration = Duration::from_millis(100);

struct Packet {
    header: DatagramHeader,
    received: Instant,
    generation: u32,
    bytes: [u8; MAX_OPUS_PACKET_BYTES],
    len: usize,
}

pub(super) struct AudioInbox(crossbeam_channel::Receiver<Packet>);

pub(crate) struct AudioSender {
    tx: crossbeam_channel::Sender<Packet>,
    sound: Arc<Sound>,
}

pub(super) fn channel(sound: Arc<Sound>) -> (AudioSender, AudioInbox) {
    let (tx, rx) = crossbeam_channel::bounded(CAPACITY);
    (AudioSender { tx, sound }, AudioInbox(rx))
}

impl AudioSender {
    pub(crate) fn push(&self, header: &DatagramHeader, payload: &[u8], received: Instant) {
        let generation = self.sound.generation.load(Acquire);
        if !self.sound.enabled.load(Acquire) {
            return;
        }
        if payload.is_empty() || payload.len() > MAX_OPUS_PACKET_BYTES {
            self.sound.dropped.fetch_add(1, Relaxed);
            return;
        }
        let mut packet = Packet {
            header: *header,
            received,
            generation,
            bytes: [0; MAX_OPUS_PACKET_BYTES],
            len: payload.len(),
        };
        packet.bytes[..payload.len()].copy_from_slice(payload);
        if self.tx.try_send(packet).is_err() {
            self.sound.dropped.fetch_add(1, Relaxed);
        }
    }
}

impl AudioInbox {
    pub(super) fn drain(
        &self,
        rx: &mut AudioRx,
        generation: u32,
        sound: &Sound,
        mut play: impl FnMut(&[u8]),
    ) {
        let before = (rx.concealed, rx.decode_errors, rx.discontinuities);
        let now = Instant::now();
        for packet in self.0.try_iter().take(CAPACITY) {
            if packet.generation != generation {
                continue;
            }
            if now.saturating_duration_since(packet.received) > MAX_AGE {
                sound.dropped.fetch_add(1, Relaxed);
                continue;
            }
            rx.receive_at(
                &packet.header,
                &packet.bytes[..packet.len],
                packet.received,
                &mut play,
            );
        }
        rx.flush_due(now, play);
        for (counter, delta) in [
            (&sound.concealed, rx.concealed - before.0),
            (&sound.decode_errors, rx.decode_errors - before.1),
            (&sound.discontinuities, rx.discontinuities - before.2),
        ] {
            if delta != 0 {
                counter.fetch_add(delta, Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::ChannelId;
    use host_server::audio::AudioTx;

    fn setup() -> (AudioSender, AudioInbox, Arc<Sound>, Vec<u8>) {
        let sound = Arc::new(Sound::default());
        assert!(sound.toggle());
        let (tx, inbox) = channel(sound.clone());
        let mut data = Vec::new();
        AudioTx::default().send(7, ChannelId::AudioHostToClient, 0, &[42; 1920], |packet| {
            data = DatagramHeader::parse(packet).unwrap().1.to_vec();
        });
        (tx, inbox, sound, data)
    }

    fn header(seq: u32) -> DatagramHeader {
        DatagramHeader::new(7, ChannelId::AudioHostToClient, 0, seq, 0, 1, 0, 0)
    }

    #[test]
    fn bounded_and_discards_expired_and_pre_mute_packets() {
        let (tx, inbox, sound, data) = setup();
        for i in 0..=CAPACITY {
            tx.push(&header(i as u32), &data, Instant::now());
        }
        assert_eq!(sound.dropped.load(Relaxed), 1);
        assert!(!sound.toggle());
        tx.push(&header(15), &data, Instant::now());
        assert!(sound.toggle());
        let mut rx = AudioRx::default();
        inbox.drain(&mut rx, 1, &sound, |_| panic!("pre-mute audio"));
        tx.push(&header(20), &data, Instant::now() - Duration::from_secs(1));
        tx.push(&header(21), &[0; MAX_OPUS_PACKET_BYTES + 1], Instant::now());
        tx.push(&header(22), &data, Instant::now());
        let mut frames = 0;
        inbox.drain(&mut rx, 1, &sound, |_| frames += 1);
        assert_eq!((frames, sound.dropped.load(Relaxed)), (1, 3));
        drop(inbox);
        tx.push(&header(23), &data, Instant::now());
        assert_eq!(sound.dropped.load(Relaxed), 4);
    }

    #[test]
    fn playback_uses_receive_time_for_reorder_and_expiry() {
        for (order, plc) in [([1, 3, 2], 0), ([1, 3, 3], 1)] {
            let (tx, inbox, sound, data) = setup();
            let mut rx = AudioRx::default();
            let at = Instant::now() - Duration::from_millis(25);
            for i in order {
                tx.push(&header(i), &data, at);
            }
            let mut frames = 0;
            inbox.drain(&mut rx, 0, &sound, |_| frames += 1);
            inbox.drain(&mut rx, 0, &sound, |_| panic!("duplicate output"));
            assert_eq!((frames, sound.concealed.load(Relaxed)), (3, plc));
        }
    }

    #[test]
    #[ignore = "release timing of audio work on the media receiver"]
    fn receiver_cost() {
        let (tx, inbox, sound, data) = setup();
        let mut rx = AudioRx::default();
        let mut inline = Vec::new();
        let mut queued = Vec::new();
        for i in 1..=2501 {
            let h = header(i);
            let start = Instant::now();
            rx.receive(&h, &data, |pcm| {
                std::hint::black_box(pcm);
            });
            inline.push(start.elapsed().as_nanos());
            let start = Instant::now();
            tx.push(&h, &data, start);
            queued.push(start.elapsed().as_nanos());
            std::hint::black_box(inbox.0.try_recv().unwrap());
        }
        for (label, costs) in [("decode", inline), ("enqueue", queued)] {
            let mut samples = costs[1..].to_vec();
            samples.sort_unstable();
            println!(
                "{label} p50/p95/p99 ns {:?}",
                [samples[1249], samples[2374], samples[2474]]
            );
        }
        assert_eq!(sound.dropped.load(Relaxed), 0);
    }
}
