//! Stereo PCM16 at 48 kHz on both sides of the codec. One 10 ms Opus packet per datagram.
use core_protocol::{ChannelId, DatagramHeader};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SAMPLES: usize = 480 * 2;
const KBPS: u32 = 96;
// Include IP/UDP, media header and space for authentication, at 100 packets/s.
pub const WIRE_KBPS: u32 = KBPS + (48 + DatagramHeader::SIZE as u32 + 32) * 8 / 10 + 1;

#[derive(Default)]
pub struct Playback {
    phase: u64,
    playing: bool,
    extra_ms: u32,
    starved: Option<Instant>,
    stable_since: Option<Instant>,
    waiting: Option<Instant>,
    pub samples: VecDeque<u8>,
}
impl Playback {
    pub fn render(
        &mut self,
        q: &mut VecDeque<u8>,
        available: u32,
        padding: u32,
        rate: u32,
        now: Instant,
    ) -> u32 {
        self.samples.clear();
        let frames = q.len() / 4;
        if rate == 0 {
            return 0;
        }
        // Free WASAPI capacity is not an underrun. Hardware can still hold audio.
        if self.playing && padding == 0 {
            self.playing = false;
            self.starved = Some(now);
            self.stable_since = None;
            self.phase = 0;
        }
        if frames == 0 {
            self.waiting = None;
            return 0;
        }
        let starting = !self.playing;
        if starting {
            if let Some(at) = self.starved.take() {
                if now.duration_since(at) <= Duration::from_millis(100) {
                    self.extra_ms = (self.extra_ms + 10).min(40);
                } else {
                    self.extra_ms = 0;
                }
            }
            let since = *self.waiting.get_or_insert(now);
            if frames < 48 * (20 + self.extra_ms as usize)
                && now.duration_since(since) < Duration::from_millis(15 + u64::from(self.extra_ms))
            {
                return 0;
            }
            self.playing = true;
            self.waiting = None;
            self.stable_since = Some(now);
        }
        if self
            .stable_since
            .is_some_and(|at| now.duration_since(at) >= Duration::from_secs(10))
        {
            self.extra_ms = self.extra_ms.saturating_sub(10);
            self.stable_since = Some(now);
        }
        let rate = rate as u64;
        // Include both queues. Drain accumulated delay gently after the link recovers.
        let buffered = frames as u64 + u64::from(padding) * 48_000 / rate;
        let step = if !starting && buffered > 48 * (25 + u64::from(self.extra_ms)) {
            48_240 // +0.5%, about two seconds per 10 ms of excess audio
        } else {
            48_000
        };
        let count = ((frames as u64 * rate).saturating_sub(self.phase))
            .div_ceil(step)
            .min(available as u64);
        // Fade only when both queues are low, never just because WASAPI has space.
        let fade = if buffered <= 480 && count < u64::from(available) {
            (rate / 500).max(1)
        } else {
            0
        };
        for n in 0..count {
            let i = (self.phase / rate) as usize;
            let f = (self.phase % rate) as i64;
            for ch in [0, 2] {
                let read = |k: usize| i16::from_le_bytes([q[k * 4 + ch], q[k * 4 + ch + 1]]) as i64;
                let x = read(i);
                let mut sample = x + (read((i + 1).min(frames - 1)) - x) * f / rate as i64;
                if count - n <= fade {
                    sample = sample * (count - n - 1) as i64 / fade as i64;
                }
                self.samples.extend((sample as i16).to_le_bytes());
            }
            self.phase += step;
        }
        let consumed = (self.phase / rate).min(frames as u64);
        q.drain(..consumed as usize * 4);
        self.phase -= consumed * rate;
        count as u32
    }
}

#[derive(Default)]
pub struct AudioTx {
    encoder: Option<opus::Encoder>,
    sid: u64,
    seq: u32,
    pcm: Vec<i16>,
    last_us: u64,
}
impl AudioTx {
    /// Discard pre-mute samples while preserving the session's packet sequence.
    pub fn restart(&mut self) {
        self.pcm.clear();
        self.encoder = None;
    }

    pub fn send(
        &mut self,
        sid: u64,
        channel: ChannelId,
        ts: u64,
        data: &[u8],
        mut send: impl FnMut(&[u8]),
    ) {
        if sid == 0 {
            return;
        }
        if sid != self.sid || ts.saturating_sub(self.last_us) > 50_000 {
            self.restart();
            self.sid = sid;
        }
        self.last_us = ts;
        if self.encoder.is_none() {
            let result =
                opus::Encoder::new(48000, opus::Channels::Stereo, opus::Application::LowDelay)
                    .and_then(|mut e| {
                        e.set_bitrate(opus::Bitrate::Bits(KBPS as i32 * 1000))?;
                        e.set_vbr(false)?;
                        Ok(e)
                    });
            match result {
                Ok(e) => self.encoder = Some(e),
                Err(e) => {
                    tracing::error!(%e,"Opus initialization failed");
                    return;
                }
            }
        }
        for pair in data.chunks_exact(4) {
            self.pcm.extend([
                i16::from_le_bytes([pair[0], pair[1]]),
                i16::from_le_bytes([pair[2], pair[3]]),
            ]);
            if self.pcm.len() != SAMPLES {
                continue;
            }
            let mut buf = [0; 512];
            let encoded = self
                .encoder
                .as_mut()
                .unwrap()
                .encode(&self.pcm, &mut buf[DatagramHeader::SIZE..]);
            self.pcm.clear();
            if let Ok(n) = encoded {
                self.seq = self.seq.wrapping_add(1);
                let hdr = DatagramHeader::new(sid, channel, 0, self.seq, 0, 1, ts, n as u16);
                buf[..DatagramHeader::SIZE].copy_from_slice(hdr.as_bytes());
                send(&buf[..DatagramHeader::SIZE + n]);
            }
        }
    }
}

#[derive(Default)]
pub struct AudioRx {
    decoder: Option<opus::Decoder>,
    sid: u64,
    last: Option<u32>,
}
impl AudioRx {
    pub fn receive(&mut self, hdr: &DatagramHeader, data: &[u8], mut play: impl FnMut(&[u8])) {
        if data.is_empty() || data.len() > 512 {
            return;
        }
        if self.sid != hdr.get_session_id() {
            self.sid = hdr.get_session_id();
            self.decoder = None;
            self.last = None;
        }
        let seq = hdr.get_frame_id();
        if self
            .last
            .is_some_and(|last| !core_transport::is_newer_frame(seq, last))
        {
            return;
        }
        if self.decoder.is_none() {
            self.decoder = opus::Decoder::new(48000, opus::Channels::Stereo).ok();
        }
        let mut pcm = [0i16; SAMPLES];
        if let Some(decoder) = self.decoder.as_mut() {
            if matches!(decoder.decode(data, &mut pcm, false), Ok(480)) {
                self.last = Some(seq);
                play(bytemuck::cast_slice(&pcm));
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_both_directions() {
        for channel in [ChannelId::AudioHostToClient, ChannelId::AudioClientToHost] {
            let mut tx = AudioTx::default();
            let mut rx = AudioRx::default();
            let mut count = 0;
            for chunk in [42; SAMPLES * 4].chunks(320) {
                tx.send(7, channel, 0, chunk, |packet| {
                    let (h, data) = DatagramHeader::parse(packet).unwrap();
                    assert_eq!(data.len(), 120);
                    assert_eq!(h.get_channel().unwrap(), channel);
                    rx.receive(h, data, |pcm| {
                        assert_eq!(pcm.len(), 1920);
                        count += 1;
                    });
                    rx.receive(h, data, |_| panic!("duplicate"));
                });
            }
            assert_eq!(count, 2);
        }
    }
    #[test]
    fn startup_jitter_resampling_and_underrun() {
        for rate in [44100, 48000, 96000] {
            let mut b = Playback::default();
            let now = Instant::now();
            let mut q = VecDeque::from(vec![1; 1920]);
            assert_eq!(b.render(&mut q, 3000, 0, rate, now), 0);
            q.extend([1; 1920]);
            assert_eq!(b.render(&mut q, 3000, 0, rate, now), rate / 50);
            assert!(q.is_empty());
            assert_eq!(b.samples.back(), Some(&1));
        }
    }

    #[test]
    fn short_starvation_adds_bounded_reserve_and_stability_reduces_it() {
        let mut b = Playback::default();
        let mut now = Instant::now();
        for _ in 0..8 {
            let mut q = VecDeque::from(vec![1; 1920 * 6]);
            assert_eq!(b.render(&mut q, 3000, 0, 48000, now), 2880);
            now += Duration::from_millis(65);
        }
        assert_eq!(b.extra_ms, 40);
        let mut q = VecDeque::from(vec![1; 1920]);
        assert_eq!(
            b.render(&mut q, 3000, 100, 48000, now + Duration::from_secs(10)),
            480
        );
        assert_eq!(b.extra_ms, 30);
        assert_eq!(
            b.render(&mut q, 3000, 0, 48000, now + Duration::from_secs(11)),
            0
        );
        q.extend([1; 3840]);
        assert_eq!(
            b.render(&mut q, 3000, 0, 48000, now + Duration::from_secs(12)),
            960
        );
        assert_eq!(b.extra_ms, 0);
    }

    #[test]
    fn fade_only_near_starvation_and_drain_excess_delay() {
        let now = Instant::now();
        let mut b = Playback::default();
        let mut q = VecDeque::from(vec![1; 3840]);
        b.render(&mut q, 3000, 0, 48000, now);
        assert_eq!(b.samples.back(), Some(&1));
        q.extend([1; 960]);
        b.render(&mut q, 3000, 48, 48000, now);
        assert_eq!(b.samples.back(), Some(&0));
        q.extend([1; 9600]);
        assert!(b.render(&mut q, 3000, 480, 48000, now) < 2400);
    }

    #[test]
    fn microphone_restart_keeps_sequence_and_discards_partial_pcm() {
        let mut tx = AudioTx::default();
        let mut rx = AudioRx::default();
        let mut played = 0;
        for seq in 1..=3 {
            tx.restart();
            tx.send(
                7,
                ChannelId::AudioClientToHost,
                0,
                &[1; 1920 + 960],
                |packet| {
                    let (h, data) = DatagramHeader::parse(packet).unwrap();
                    assert_eq!(h.get_frame_id(), seq);
                    rx.receive(h, data, |_| played += 1);
                },
            );
        }
        assert_eq!(played, 3);
    }
}
