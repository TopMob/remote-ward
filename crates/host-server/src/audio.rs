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
    waiting: Option<Instant>,
    pub samples: VecDeque<u8>,
}
impl Playback {
    pub fn render(&mut self, q: &mut VecDeque<u8>, available: u32, rate: u32, now: Instant) -> u32 {
        self.samples.clear();
        let frames = q.len() / 4;
        if frames == 0 || rate == 0 {
            self.waiting = None;
            self.playing = false;
            self.phase = 0;
            return 0;
        }
        if !self.playing {
            let since = *self.waiting.get_or_insert(now);
            if frames < 960 && now.duration_since(since) < Duration::from_millis(15) {
                return 0;
            }
            self.playing = true;
            self.waiting = None;
        }
        let rate = rate as u64;
        let count = ((frames as u64 * rate).saturating_sub(self.phase))
            .div_ceil(48000)
            .min(available as u64);
        let underrun = count < available as u64;
        let fade = (rate / 500).max(1);
        for n in 0..count {
            let i = (self.phase / rate) as usize;
            let f = (self.phase % rate) as i64;
            for ch in [0, 2] {
                let read = |k: usize| i16::from_le_bytes([q[k * 4 + ch], q[k * 4 + ch + 1]]) as i64;
                let x = read(i);
                let mut sample = x + (read((i + 1).min(frames - 1)) - x) * f / rate as i64;
                if underrun && count - n <= fade {
                    sample = sample * (count - n - 1) as i64 / fade as i64;
                }
                self.samples.extend((sample as i16).to_le_bytes());
            }
            self.phase += 48000;
        }
        let consumed = (self.phase / rate).min(frames as u64);
        q.drain(..consumed as usize * 4);
        self.phase -= consumed * rate;
        if underrun {
            self.playing = false;
            self.phase = 0;
        }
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
            self.pcm.clear();
            self.encoder = None;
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
            assert_eq!(b.render(&mut q, 3000, rate, now), 0);
            q.extend([1; 1920]);
            assert_eq!(b.render(&mut q, 3000, rate, now), rate / 50);
            assert!(q.is_empty());
            assert_eq!(b.samples.back(), Some(&0));
        }
    }
}
