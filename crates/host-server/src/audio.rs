//! Stereo PCM16 at 48 kHz on both sides of the codec. One 10 ms Opus packet per datagram.
use core_protocol::{ChannelId, DatagramHeader};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SAMPLES: usize = 480 * 2;
const KBPS: u32 = 160;
const MIC_KBPS: u32 = 64;
pub const MAX_OPUS_PACKET_BYTES: usize = 1024;
const MAX_PLC_FRAMES: u32 = 3;
// Include IP/UDP, media header and space for authentication, at 100 packets/s.
pub const WIRE_KBPS: u32 = KBPS + (48 + DatagramHeader::SIZE as u32 + 32) * 8 / 10 + 1;

pub const MIC_WIRE_KBPS: u32 = WIRE_KBPS - KBPS + MIC_KBPS;

pub fn reserve_kbps(sound: bool, microphone: bool) -> u32 {
    sound as u32 * WIRE_KBPS + microphone as u32 * MIC_WIRE_KBPS
}

/// Отключает системное приглушение громкости (Windows Communications Ducking)
/// для аудиосессии WASAPI и при желании логирует текущий уровень громкости/mute в микшере.
///
/// # Safety
/// `audio_client` должен быть уже инициализирован (`IAudioClient::Initialize`).
pub unsafe fn disable_session_ducking(
    audio_client: &windows::Win32::Media::Audio::IAudioClient,
    label: &str,
    log_volume: bool,
) {
    use windows::core::Interface;
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::Media::Audio::{
        IAudioSessionControl, IAudioSessionControl2, ISimpleAudioVolume,
    };

    match audio_client.GetService::<IAudioSessionControl>() {
        Ok(ctrl) => match ctrl.cast::<IAudioSessionControl2>() {
            Ok(ctrl2) => {
                if let Err(e) = ctrl2.SetDuckingPreference(BOOL::from(true)) {
                    tracing::warn!(%e, "[WASAPI] Не удалось отключить ducking для {label}");
                }
            }
            Err(e) => {
                tracing::warn!(%e, "[WASAPI] IAudioSessionControl2 недоступен для {label}");
            }
        },
        Err(e) => {
            tracing::warn!(%e, "[WASAPI] IAudioSessionControl недоступен для {label}");
        }
    }

    if log_volume {
        if let Ok(vol) = audio_client.GetService::<ISimpleAudioVolume>() {
            let master = vol.GetMasterVolume().ok();
            let muted = vol.GetMute().ok().map(|b| b.as_bool());
            tracing::info!(
                master_volume = ?master,
                muted = ?muted,
                "[WASAPI] Уровень сессии {label}"
            );
        }
    }
}

#[derive(Default)]
pub struct Playback {
    pub underruns: u32,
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
            self.underruns = self.underruns.saturating_add(1);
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
                let pause = now.duration_since(at);
                if pause <= Duration::from_millis(100) {
                    self.extra_ms = (self.extra_ms + 10).min(40);
                } else if pause >= Duration::from_secs(1) {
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
        let target = 48 * (20 + u64::from(self.extra_ms));
        let padding_48k = u64::from(padding) * 48_000 / rate;
        let step = if !starting && buffered > target + 240 {
            48_240
        } else if !starting && padding_48k > 240 && buffered < target {
            48_000 - (target - buffered).min(240)
        } else {
            48_000
        };
        let count = ((frames as u64 * rate).saturating_sub(self.phase))
            .div_ceil(step)
            .min(available as u64);
        // Fade only when total buffered audio is low (<= 10 ms), our queue ran dry,
        // and the hardware buffer is nearly empty (<= 5 ms) — never on normal playback or startup.
        let will_consume = (self.phase + count * step) / rate;
        let fade = if !starting
            && buffered <= 480
            && padding_48k <= 240
            && will_consume >= frames as u64
            && count < u64::from(available)
        {
            (rate / 500).max(1).min(count)
        } else {
            0
        };
        if step == rate && self.phase == 0 && fade == 0 {
            self.samples.extend(q.drain(..count as usize * 4));
            return count as u32;
        }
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
    mono: bool,
    last_encoder_error: Option<Instant>,
}
impl AudioTx {
    /// Discard pre-mute samples while preserving the session's packet sequence.
    pub fn restart(&mut self) {
        self.pcm.clear();
        self.encoder = None;
        self.last_encoder_error = None;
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
        let mono = channel == ChannelId::AudioClientToHost;
        let new_session = sid != self.sid;
        if new_session || self.mono != mono {
            self.mono = mono;
            self.restart();
            self.sid = sid;
            if new_session {
                self.seq = 0;
            }
        } else if ts < self.last_us || ts.saturating_sub(self.last_us) > 50_000 {
            // Discard stale partial PCM after silence or clock rollback without tearing down Opus.
            self.pcm.clear();
        }
        self.last_us = ts;
        if self.encoder.is_none() {
            let (channels, bitrate) = if mono {
                (opus::Channels::Mono, MIC_KBPS)
            } else {
                (opus::Channels::Stereo, KBPS)
            };
            let result = opus::Encoder::new(48000, channels, opus::Application::LowDelay).and_then(
                |mut e| {
                    e.set_bitrate(opus::Bitrate::Bits(bitrate as i32 * 1000))?;
                    e.set_vbr(true)?;
                    Ok(e)
                },
            );
            match result {
                Ok(e) => {
                    self.encoder = Some(e);
                    self.last_encoder_error = None;
                }
                Err(e) => {
                    let now = Instant::now();
                    let should_log = self
                        .last_encoder_error
                        .is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(5));
                    if should_log {
                        tracing::error!(%e, "Opus initialization failed");
                        self.last_encoder_error = Some(now);
                    }
                    return;
                }
            }
        }
        let mut emitted_packets = 0u64;
        for pair in data.chunks_exact(4) {
            let l = i16::from_le_bytes([pair[0], pair[1]]);
            let r = i16::from_le_bytes([pair[2], pair[3]]);
            if mono {
                self.pcm.push(((l as i32 + r as i32) / 2) as i16);
            } else {
                self.pcm.extend([l, r]);
            }
            if self.pcm.len() != if mono { 480 } else { SAMPLES } {
                continue;
            }
            let mut buf = [0; DatagramHeader::SIZE + MAX_OPUS_PACKET_BYTES];
            let encoded = self
                .encoder
                .as_mut()
                .unwrap()
                .encode(&self.pcm, &mut buf[DatagramHeader::SIZE..]);
            self.pcm.clear();
            if let Ok(n) = encoded {
                self.seq = self.seq.wrapping_add(1);
                let pkt_ts = ts.saturating_add(emitted_packets.saturating_mul(10_000));
                emitted_packets = emitted_packets.saturating_add(1);
                let hdr = DatagramHeader::new(sid, channel, 0, self.seq, 0, 1, pkt_ts, n as u16);
                buf[..DatagramHeader::SIZE].copy_from_slice(hdr.as_bytes());
                send(&buf[..DatagramHeader::SIZE + n]);
            }
        }
    }
}

const REORDER_WAIT: Duration = Duration::from_millis(10);
const MAX_REORDER_DISTANCE: u32 = 8;
struct PendingAudio {
    seq: u32,
    received: Instant,
    len: usize,
    bytes: [u8; MAX_OPUS_PACKET_BYTES],
}

#[derive(Default)]
pub struct AudioRx {
    pending: Vec<PendingAudio>,
    decoder: Option<opus::Decoder>,
    sid: u64,
    last: Option<u32>,
    pub concealed: u32,
    pub decode_errors: u32,
    pub discontinuities: u32,
}
impl AudioRx {
    pub fn receive(&mut self, hdr: &DatagramHeader, data: &[u8], play: impl FnMut(&[u8])) {
        self.receive_at(hdr, data, Instant::now(), play);
    }

    pub fn receive_at(
        &mut self,
        hdr: &DatagramHeader,
        data: &[u8],
        now: Instant,
        mut play: impl FnMut(&[u8]),
    ) {
        if hdr.get_session_id() == 0 || data.is_empty() || data.len() > MAX_OPUS_PACKET_BYTES {
            return;
        }
        if self.sid != hdr.get_session_id() {
            self.pending.clear();
            self.sid = hdr.get_session_id();
            self.decoder = None;
            self.last = None;
        }
        let seq = hdr.get_frame_id();
        self.flush_due(now, &mut play);
        if let Some(last) = self.last {
            if !core_transport::is_newer_frame(seq, last)
                || self.pending.iter().any(|p| p.seq == seq)
            {
                return;
            }
            let gap = seq.wrapping_sub(last) - 1;
            if gap > MAX_REORDER_DISTANCE || (gap > MAX_PLC_FRAMES && self.pending.is_empty()) {
                self.drain_pending(None, &mut play);
            } else if gap > 0 {
                let mut packet = PendingAudio {
                    seq,
                    received: now,
                    len: data.len(),
                    bytes: [0; MAX_OPUS_PACKET_BYTES],
                };
                packet.bytes[..data.len()].copy_from_slice(data);
                self.pending.push(packet);
                return;
            }
        }
        self.decode(seq, data, &mut play);
        self.flush_due(now, &mut play);
    }

    pub fn pending_session(&self) -> Option<u64> {
        (!self.pending.is_empty()).then_some(self.sid)
    }

    pub fn flush_due(&mut self, now: Instant, mut play: impl FnMut(&[u8])) {
        self.drain_pending(Some(now), &mut play);
    }

    fn drain_pending(&mut self, now: Option<Instant>, play: &mut impl FnMut(&[u8])) {
        while let Some(last) = self.last {
            let Some((pos, head)) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.seq.wrapping_sub(last))
            else {
                break;
            };
            if head.seq != last.wrapping_add(1)
                && now.is_some_and(|now| {
                    self.pending
                        .iter()
                        .all(|p| now.saturating_duration_since(p.received) < REORDER_WAIT)
                })
            {
                break;
            }
            let packet = self.pending.swap_remove(pos);
            self.decode(packet.seq, &packet.bytes[..packet.len], play);
        }
    }

    fn decode(&mut self, seq: u32, data: &[u8], play: &mut impl FnMut(&[u8])) {
        let gap = self
            .last
            .map_or(0, |last| seq.wrapping_sub(last).saturating_sub(1));
        if gap > MAX_PLC_FRAMES {
            self.discontinuities = self.discontinuities.saturating_add(1);
            self.decoder = None;
        }
        if self.decoder.is_none() {
            self.decoder = opus::Decoder::new(48000, opus::Channels::Stereo).ok();
        }
        let mut pcm = [0i16; SAMPLES];
        if let Some(decoder) = self.decoder.as_mut() {
            let mut conceal = |decoder: &mut opus::Decoder, pcm: &mut [i16]| {
                if matches!(decoder.decode(&[], pcm, false), Ok(480)) {
                    self.concealed = self.concealed.saturating_add(1);
                    play(bytemuck::cast_slice(pcm));
                }
            };
            if gap <= MAX_PLC_FRAMES {
                for _ in 0..gap {
                    conceal(decoder, &mut pcm);
                }
            }
            self.last = Some(seq);
            if matches!(decoder.decode(data, &mut pcm, false), Ok(480)) {
                play(bytemuck::cast_slice(&pcm));
            } else {
                self.decode_errors = self.decode_errors.saturating_add(1);
                conceal(decoder, &mut pcm);
            }
        }
    }
}
#[cfg(test)]
mod pacing_tests;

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
                    assert!(!data.is_empty() && data.len() <= MAX_OPUS_PACKET_BYTES);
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
    fn mic_is_mono_and_desktop_preserves_distinct_channels() {
        for channel in [ChannelId::AudioHostToClient, ChannelId::AudioClientToHost] {
            let mut tx = AudioTx::default();
            let mut rx = AudioRx::default();
            let mut decoded = Vec::new();
            for frame in 0..10 {
                let mut pcm = sine_pcm_10ms(frame * 480, 440., 12000.);
                for pair in pcm.chunks_exact_mut(4) {
                    pair[2..].fill(0);
                }
                tx.send(7, channel, frame as u64 * 10000, &pcm, |pkt| {
                    let (h, data) = DatagramHeader::parse(pkt).unwrap();
                    rx.receive(h, data, |out| decoded.extend_from_slice(out));
                });
            }
            assert!(pcm_rms(&decoded) > 2500.);
            let equal = decoded.chunks_exact(4).all(|p| p[..2] == p[2..]);
            assert_eq!(equal, channel == ChannelId::AudioClientToHost);
        }
        assert_eq!(reserve_kbps(true, true), WIRE_KBPS + MIC_WIRE_KBPS);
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
    fn playback_tracks_a_faster_output_clock_without_periodic_restarts() {
        for rate in [44_100, 48_000, 96_000] {
            let start = Instant::now();
            let mut playback = Playback::default();
            let mut q = VecDeque::from(vec![0; 3840]);
            let mut padding = playback.render(&mut q, rate, 0, rate, start);
            for tick in 1..=2000 {
                padding = padding.saturating_sub(rate / 100 + 1);
                q.extend([0; 1920]);
                padding += playback.render(
                    &mut q,
                    rate / 20 - padding,
                    padding,
                    rate,
                    start + Duration::from_millis(tick * 10),
                );
                assert!((rate / 80..=rate / 40).contains(&padding));
            }
            assert_eq!(playback.underruns, 0);
        }
    }

    #[test]
    fn moderate_pause_preserves_reserve_until_recovery() {
        let now = Instant::now();
        let mut playback = Playback {
            extra_ms: 30,
            starved: Some(now),
            ..Default::default()
        };
        let mut queue = VecDeque::from(vec![1; 3840]);
        assert_eq!(
            playback.render(&mut queue, 3000, 0, 48000, now + Duration::from_millis(101)),
            0
        );
        assert_eq!(playback.extra_ms, 30);
        assert_eq!(
            playback.render(&mut queue, 3000, 0, 48000, now + Duration::from_millis(146)),
            960
        );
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
        // When hardware still holds 10 ms (480 frames), draining a tiny queue must not fade to 0.
        q.extend([1; 480]);
        b.render(&mut q, 3000, 480, 48000, now);
        assert_eq!(b.samples.back(), Some(&1));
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

    fn sine_pcm_10ms(start_frame: usize, freq_hz: f64, amp: f64) -> Vec<u8> {
        let mut out = Vec::with_capacity(SAMPLES * 2);
        for i in 0..480 {
            let t = (start_frame + i) as f64 / 48_000.0;
            let sample = (2.0 * std::f64::consts::PI * freq_hz * t).sin() * amp;
            let s = sample.round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn pcm_rms(bytes: &[u8]) -> f64 {
        let samples: &[i16] = bytemuck::cast_slice(bytes);
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum_sq / samples.len() as f64).sqrt()
    }

    #[test]
    fn preserves_signal_level_across_silence_gap_without_recreating_encoder() {
        let mut tx = AudioTx::default();
        let mut rx = AudioRx::default();
        let mut decoded = Vec::new();
        let mut input_rms_sum = 0.0;
        for f in 0..6 {
            let pcm = sine_pcm_10ms(f * 480, 440.0, 10_000.0);
            input_rms_sum += pcm_rms(&pcm);
            tx.send(
                1,
                ChannelId::AudioHostToClient,
                f as u64 * 10_000,
                &pcm,
                |pkt| {
                    let (h, data) = DatagramHeader::parse(pkt).unwrap();
                    rx.receive(h, data, |out| decoded.extend_from_slice(out));
                },
            );
        }
        let enc_ptr = tx.encoder.as_ref().unwrap() as *const opus::Encoder;
        // Simulate a 100 ms silence gap with a trailing partial sample.
        let tail = vec![0u8; 40];
        let mut after_gap = sine_pcm_10ms(6 * 480, 440.0, 10_000.0);
        tx.send(1, ChannelId::AudioHostToClient, 200_000, &tail, |_| {});
        assert!(tx.pcm.len() == 20);
        tx.send(
            1,
            ChannelId::AudioHostToClient,
            300_000,
            &after_gap,
            |pkt| {
                let (h, data) = DatagramHeader::parse(pkt).unwrap();
                rx.receive(h, data, |out| decoded.extend_from_slice(out));
            },
        );
        assert_eq!(
            tx.encoder.as_ref().unwrap() as *const opus::Encoder,
            enc_ptr,
            "silence gap must not recreate the Opus encoder"
        );
        // Check steady-state RMS ratio (skipping initial codec ramp-up frame).
        after_gap.clear();
        let steady = &decoded[SAMPLES * 2 * 2..];
        let avg_in_rms = input_rms_sum / 6.0;
        let out_rms = pcm_rms(steady);
        assert!(
            out_rms > avg_in_rms * 0.85 && out_rms < avg_in_rms * 1.15,
            "unexpected audio attenuation: in_rms={avg_in_rms:.1}, out_rms={out_rms:.1}"
        );
    }

    #[test]
    fn reorder_and_expire_both_audio_directions() {
        for channel in [ChannelId::AudioHostToClient, ChannelId::AudioClientToHost] {
            let mut tx = AudioTx::default();
            let mut packets = Vec::new();
            for i in 0..12 {
                tx.send(
                    7,
                    channel,
                    10000 * i,
                    &sine_pcm_10ms(i as usize * 480, 440., 10000.),
                    |pkt| packets.push(pkt.to_vec()),
                );
            }
            let now = Instant::now();
            let mut rx = AudioRx::default();
            let mut count = 0;
            for (idx, expected) in [(0, 1), (2, 1), (2, 1), (1, 3), (4, 3)] {
                let (h, data) = DatagramHeader::parse(&packets[idx]).unwrap();
                rx.receive_at(h, data, now, |_| count += 1);
                assert_eq!(count, expected);
            }
            assert_eq!(rx.concealed, 0);
            rx.flush_due(now + Duration::from_millis(9), |_| panic!("early PLC"));
            rx.flush_due(now + REORDER_WAIT, |_| count += 1);
            assert_eq!((count, rx.concealed), (5, 1));
            let (h, data) = DatagramHeader::parse(&packets[11]).unwrap();
            rx.receive_at(h, data, now + Duration::from_secs(2), |_| count += 1);
            assert_eq!((count, rx.concealed), (6, 1));
        }
    }

    #[test]
    fn burst_preserves_pending_audio_and_conceals_each_gap_once() {
        for channel in [ChannelId::AudioHostToClient, ChannelId::AudioClientToHost] {
            let mut packet = Vec::new();
            AudioTx::default().send(7, channel, 0, &[42; 1920], |data| packet = data.to_vec());
            let (_, data) = DatagramHeader::parse(&packet).unwrap();
            for start in [1_u32, u32::MAX - 2] {
                for (order, bad, expected) in [
                    (&[0, 2, 3, 4, 5][..], None, (6, 1)),
                    (&[0, 2, 3, 4, 5, 1, 3][..], None, (6, 0)),
                    (&[0, 2, 3, 4, 5][..], Some(2), (6, 2)),
                    (&[0, 2, 3, 4, 5, 20][..], None, (7, 1)),
                ] {
                    let mut rx = AudioRx::default();
                    let mut count = 0;
                    let now = Instant::now();
                    for &idx in order {
                        let header = DatagramHeader::new(
                            7,
                            channel,
                            0,
                            start.wrapping_add(idx),
                            0,
                            1,
                            0,
                            data.len() as u16,
                        );
                        rx.receive_at(
                            &header,
                            if bad == Some(idx) { &[0xff] } else { data },
                            now,
                            |_| count += 1,
                        );
                        assert!(rx.pending.len() <= MAX_REORDER_DISTANCE as usize);
                    }
                    rx.flush_due(now + REORDER_WAIT, |_| count += 1);
                    assert_eq!((count, rx.concealed), expected);
                    assert_eq!(rx.decode_errors, u32::from(bad.is_some()));
                    assert_eq!(rx.discontinuities, u32::from(order.contains(&20)));
                    assert!(rx.pending.is_empty());
                }
            }
        }
    }

    #[test]
    fn audio_rx_plc_conceals_short_packet_gaps() {
        let mut tx = AudioTx::default();
        let mut rx = AudioRx::default();
        let mut packets = Vec::new();
        for f in 0..6 {
            let pcm = sine_pcm_10ms(f * 480, 440.0, 10_000.0);
            tx.send(
                9,
                ChannelId::AudioHostToClient,
                f as u64 * 10_000,
                &pcm,
                |pkt| {
                    packets.push(pkt.to_vec());
                },
            );
        }
        assert_eq!(packets.len(), 6);
        let mut outputs = Vec::new();
        // Deliver frames 0, 1, 2, skip 3 and 4, then deliver 5.
        for idx in [0, 1, 2, 5] {
            let (h, data) = DatagramHeader::parse(&packets[idx]).unwrap();
            rx.receive(h, data, |pcm| outputs.push(pcm.to_vec()));
        }
        rx.flush_due(Instant::now() + REORDER_WAIT, |pcm| {
            outputs.push(pcm.to_vec())
        });
        assert_eq!(outputs.len(), 6, "PLC must synthesize the 2 missing frames");
        assert!(
            pcm_rms(&outputs[3]) > 1_000.0,
            "PLC frame 3 must not be silence"
        );
        assert!(
            pcm_rms(&outputs[4]) > 1_000.0,
            "PLC frame 4 must not be silence"
        );
    }

    #[test]
    fn fade_clamps_to_available_frames_without_step_drop() {
        let now = Instant::now();
        let mut playback = Playback::default();
        let mut queue = VecDeque::from(vec![0u8; 3840]);
        playback.render(&mut queue, 3000, 0, 48_000, now);
        let sample = 10_000i16.to_le_bytes();
        let mut tail = VecDeque::with_capacity(16);
        for _ in 0..8 {
            tail.extend(sample);
        }
        assert_eq!(playback.render(&mut tail, 3000, 48, 48_000, now), 4);
        let left: Vec<i16> = playback
            .samples
            .make_contiguous()
            .chunks_exact(4)
            .map(|frame| i16::from_le_bytes([frame[0], frame[1]]))
            .collect();
        assert_eq!(left, vec![7500, 5000, 2500, 0]);
    }

    #[test]
    fn audio_tx_resets_sequence_on_new_session_advances_timestamps_and_clears_rollback() {
        let mut tx = AudioTx::default();
        let mut timestamps = Vec::new();
        let mut seqs = Vec::new();
        tx.send(
            10,
            ChannelId::AudioHostToClient,
            50_000,
            &sine_pcm_10ms(0, 440.0, 8_000.0)
                .into_iter()
                .chain(sine_pcm_10ms(480, 440.0, 8_000.0))
                .collect::<Vec<_>>(),
            |pkt| {
                let (h, _) = DatagramHeader::parse(pkt).unwrap();
                seqs.push(h.get_frame_id());
                timestamps.push(h.get_timestamp_us());
            },
        );
        assert_eq!(seqs, vec![1, 2]);
        assert_eq!(timestamps, vec![50_000, 60_000]);

        tx.send(10, ChannelId::AudioHostToClient, 70_000, &[0u8; 40], |_| {});
        assert!(!tx.pcm.is_empty());
        tx.send(10, ChannelId::AudioHostToClient, 65_000, &[0u8; 4], |_| {});
        assert_eq!(tx.pcm.len(), 2);

        let mut new_sid_seq = None;
        tx.send(
            11,
            ChannelId::AudioHostToClient,
            1_000,
            &[0u8; 1920],
            |pkt| {
                let (h, _) = DatagramHeader::parse(pkt).unwrap();
                new_sid_seq = Some(h.get_frame_id());
            },
        );
        assert_eq!(new_sid_seq, Some(1));
    }

    #[test]
    fn audio_rx_rejects_zero_session_id() {
        let mut packet = Vec::new();
        AudioTx::default().send(7, ChannelId::AudioHostToClient, 0, &[42; 1920], |data| {
            packet = data.to_vec();
        });
        let (_, payload) = DatagramHeader::parse(&packet).unwrap();
        let mut rx = AudioRx::default();
        let hdr = DatagramHeader::new(
            0,
            ChannelId::AudioHostToClient,
            0,
            1,
            0,
            1,
            0,
            payload.len() as u16,
        );
        rx.receive(&hdr, payload, |_| {
            panic!("zero session id must be rejected")
        });
        assert_eq!(rx.sid, 0);
        assert_eq!(rx.last, None);
    }
}
