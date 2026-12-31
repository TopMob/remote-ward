use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub struct Traffic {
    pub control: u64,
    pub audio: u64,
    pub video: u64,
    pub repairs: u64,
    pub errors: u64,
    pub audio_gap_us: u64,
}

#[derive(Default)]
pub(crate) struct Egress {
    pub(crate) total: u64,
    pub(crate) rate: u32,
    last: Option<Instant>,
    debt: u64,
    audio: Option<Instant>,
    traffic: Traffic,
}

impl Egress {
    fn drain(&mut self, now: Instant) {
        if let Some(last) = self.last {
            let elapsed = now.saturating_duration_since(last).as_nanos() as u64;
            self.debt = self
                .debt
                .saturating_sub(elapsed.saturating_mul(self.rate.into()));
        }
        self.last = Some(now);
    }

    pub fn configure(&mut self, kbps: u32) -> Traffic {
        self.drain(Instant::now());
        self.rate = kbps.max(1);
        std::mem::take(&mut self.traffic)
    }

    pub fn delay(&mut self, now: Instant) -> Duration {
        self.drain(now);
        Duration::from_nanos(self.debt / u64::from(self.rate.max(1)))
    }

    pub fn record(
        &mut self,
        bytes: std::io::Result<usize>,
        media: Option<&[u8]>,
    ) -> std::io::Result<Option<u64>> {
        let bytes = bytes.inspect_err(|_| self.traffic.errors += 1)? as u64;
        self.total = self.total.wrapping_add(bytes + 48);
        let now = Instant::now();
        self.charge(now, bytes);
        let mut audio_gap = None;
        if let Some((header, _)) = media.and_then(|m| core_protocol::DatagramHeader::parse(m).ok())
        {
            match header.get_channel() {
                Ok(
                    core_protocol::ChannelId::AudioHostToClient
                    | core_protocol::ChannelId::AudioClientToHost,
                ) => {
                    if let Some(last) = self.audio.replace(now) {
                        let gap_us = now.duration_since(last).as_micros() as u64;
                        self.traffic.audio_gap_us = self.traffic.audio_gap_us.max(gap_us);
                        audio_gap = Some(gap_us);
                    }
                    self.traffic.audio += bytes;
                }
                Ok(core_protocol::ChannelId::Video) if header.is_hole_punch() => {
                    self.traffic.control += bytes
                }
                Ok(core_protocol::ChannelId::Video) if header.is_retransmit() => {
                    self.traffic.repairs += bytes
                }
                Ok(core_protocol::ChannelId::Video) => self.traffic.video += bytes,
                _ => self.traffic.control += bytes,
            }
        } else {
            self.traffic.control += bytes;
        }
        Ok(audio_gap)
    }

    fn charge(&mut self, now: Instant, bytes: u64) {
        self.drain(now);
        self.debt = self
            .debt
            .saturating_add(bytes * 8_000_000)
            .min(u64::from(self.rate) * 250_000_000);
    }
}

#[test]
fn protected_bytes_including_repairs_are_charged_once() {
    use core_protocol::{flags, ChannelId, DatagramHeader};
    let mut budget = Egress::default();
    budget.configure(1_000);
    for (channel, flags) in [
        (ChannelId::Video, 0),
        (ChannelId::Video, flags::RETRANSMIT),
        (ChannelId::AudioHostToClient, 0),
        (ChannelId::AudioClientToHost, 0),
    ] {
        let h = DatagramHeader::new(1, channel, flags, 1, 0, 1, 0, 0);
        budget.record(Ok(64), Some(h.as_bytes())).unwrap();
    }
    budget.record(Ok(50), None).unwrap();
    assert!(budget
        .record(Err(std::io::ErrorKind::WouldBlock.into()), None)
        .is_err());
    let t = budget.configure(2_000);
    assert_eq!(
        (t.video, t.repairs, t.audio, t.control, t.errors),
        (64, 64, 128, 50, 1)
    );
    assert_eq!(budget.configure(2_000).video, 0);
}

#[test]
fn idle_has_no_credit_and_directions_drain_independently() {
    let mut down = Egress::default();
    let mut up = Egress::default();
    down.configure(8_000);
    up.configure(1_000);
    let now = Instant::now() + Duration::from_secs(60);
    down.charge(now, 32_000);
    up.charge(now, 1250);
    assert_eq!(down.delay(now), Duration::from_millis(32));
    assert_eq!(up.delay(now), Duration::from_millis(10));
    let next = now + Duration::from_millis(12);
    assert!(up.delay(next).is_zero());
    assert_eq!(down.delay(next), Duration::from_millis(20));
    down.charge(next, 5_000_000);
    assert_eq!(down.delay(next), Duration::from_millis(250));
}
