use super::{Meta, Packet};
use std::time::{Duration, Instant};

pub(super) const CHUNK: usize = 1080;
const WINDOW: usize = 64;
const WIRE_BITS: u64 = 1280 * 8;

pub(super) struct Outgoing {
    pub meta: Meta,
    bytes: Vec<u8>,
    sent: Vec<Option<Instant>>,
    retries: Vec<u8>,
    next: usize,
    mask: u64,
    pub progress: Instant,
    last_loss: Option<Instant>,
    pace: Instant,
}

impl Outgoing {
    pub fn new(meta: Meta, bytes: Vec<u8>, now: Instant) -> Self {
        let chunks = bytes.len().div_ceil(CHUNK);
        Self {
            meta,
            sent: vec![None; chunks],
            retries: vec![0; chunks],
            bytes,
            next: 0,
            mask: 0,
            progress: now,
            last_loss: None,
            pace: now,
        }
    }
    pub fn percent(&self) -> u32 {
        if self.sent.is_empty() {
            return 0;
        }
        (self.next.min(self.sent.len()) * 100 / self.sent.len()) as u32
    }
    pub fn ack(&mut self, next: usize, mask: u64, now: Instant) {
        if next < self.next || next > self.sent.len() {
            return;
        }
        if next > self.next {
            self.mask = 0;
            self.next = next;
            self.progress = now;
        }
        if next == self.sent.len() {
            self.mask = 0;
        } else {
            self.mask |= mask & !1;
        }
    }
    pub fn burst(&mut self, now: Instant, kbps: u32, congested: bool, send: &impl Fn(Packet)) {
        if kbps == 0 || self.next >= self.sent.len() || now < self.pace {
            return;
        }
        let slow = congested
            || self
                .last_loss
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1));
        let rate = if slow { kbps.min(1000) } else { kbps };
        let interval = Duration::from_micros((WIRE_BITS * 1000).div_ceil(u64::from(rate.max(1))));
        let floor = now
            .checked_sub(interval.min(Duration::from_millis(4)) * 3)
            .unwrap_or(now);
        self.pace = self.pace.max(floor);
        let mut budget = if slow { 1 } else { 4 };
        for i in self.next..self.sent.len().min(self.next + WINDOW) {
            if self.mask & (1 << (i - self.next)) != 0 {
                continue;
            }
            if let Some(at) = self.sent[i] {
                let base = if slow { 350u64 } else { 130 };
                let rto = Duration::from_millis((base << self.retries[i].min(4)).min(2_000));
                if now.duration_since(at) < rto {
                    continue;
                }
                self.retries[i] = self.retries[i].saturating_add(1);
                self.last_loss = Some(now);
            }
            self.sent[i] = Some(now);
            let start = i * CHUNK;
            send(Packet::Data {
                meta: self.meta,
                index: i as u32,
                bytes: self.bytes[start..self.bytes.len().min(start + CHUNK)].to_vec(),
            });
            budget -= 1;
            self.pace += interval;
            if budget == 0 || self.pace > now {
                break;
            }
        }
    }
}

pub(super) struct Incoming {
    pub meta: Meta,
    pub bytes: Vec<u8>,
    next: usize,
    mask: u64,
    pub progress: Instant,
}

impl Incoming {
    pub fn new(meta: Meta, now: Instant) -> Self {
        Self {
            meta,
            bytes: Vec::new(),
            next: 0,
            mask: 0,
            progress: now,
        }
    }
    pub fn percent(&self) -> u32 {
        let chunks = (self.meta.size as usize).div_ceil(CHUNK);
        if chunks == 0 {
            return 0;
        }
        (self.next.min(chunks) * 100 / chunks) as u32
    }
    pub fn push(&mut self, index: usize, bytes: &[u8], now: Instant) -> bool {
        if index < self.next || index >= self.next + WINDOW {
            return false;
        }
        let total = self.meta.size as usize;
        let Some(start) = index.checked_mul(CHUNK) else {
            return false;
        };
        let bit = 1 << (index - self.next);
        if self.mask & bit != 0 || start >= total || bytes.len() != CHUNK.min(total - start) {
            return false;
        }
        let end = start + bytes.len();
        if end > self.bytes.capacity() {
            let capacity = end.max(self.bytes.capacity() * 2).min(total);
            if self
                .bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .is_err()
            {
                return false;
            }
        }
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        self.bytes[start..end].copy_from_slice(bytes);
        self.mask |= bit;
        self.progress = now;
        while self.mask & 1 != 0 {
            self.mask >>= 1;
            self.next += 1;
        }
        self.next * CHUNK >= total
    }
    pub fn ack(&self) -> Packet {
        Packet::Ack {
            id: self.meta.id,
            next: self.next as u32,
            mask: self.mask,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{clipboard::Kind, server::video_payload_kbps};
    use core_protocol::ControlMessage;
    use std::cell::RefCell;

    #[test]
    fn incoming_grows_only_for_valid_chunks_and_waits_for_the_declared_end() {
        let now = Instant::now();
        let meta = Meta {
            id: 1,
            base: 0,
            size: 20 << 20,
            raw: 128 << 20,
            crc: 0,
            kind: Kind::Dib,
        };
        assert!(super::super::payload::allowed(meta, false));
        let mut rx = Incoming::new(meta, now);
        assert!(!rx.push(WINDOW, &[1; CHUNK], now));
        assert!(!rx.push(0, &[1; CHUNK - 1], now));
        assert_eq!(rx.bytes.capacity(), 0);
        assert!(!rx.push(1, &[2; CHUNK], now));
        assert!(!rx.push(0, &[1; CHUNK], now));
        assert_eq!(rx.bytes.len(), 2 * CHUNK);
        assert!(rx.bytes.capacity() < WINDOW * CHUNK);
        assert_eq!(rx.bytes[CHUNK], 2);
        assert_eq!(rx.percent(), 0);
        assert!(matches!(
            rx.ack(),
            Packet::Ack {
                next: 2,
                mask: 0,
                ..
            }
        ));
    }

    #[test]
    fn video_and_clipboard_fit_after_packetization() {
        for link in [1000u32, 3000, 10000, 100000] {
            for fps in [30u32, 60, 120, 240] {
                let media = link - crate::audio::WIRE_KBPS;
                let available = media - super::super::transfer_kbps(media, false);
                let video = video_payload_kbps(available, fps);
                let packets = (video * 1000)
                    .div_ceil(core_protocol::DEFAULT_MAX_PAYLOAD_SIZE as u32 * 8)
                    + fps
                    - 1;
                assert!(video > 0 && video * 1000 + packets * 112 * 8 + 8000 <= available * 1000);
            }
        }
        assert_eq!(video_payload_kbps(0, 240), 1);
    }

    #[test]
    fn clipboard_link_model() {
        for link in [1000u32, 3000, 10000] {
            for copy in [false, true] {
                let start = Instant::now();
                let bytes = vec![0; 64 * CHUNK];
                let meta = Meta {
                    id: 1,
                    base: 0,
                    size: bytes.len() as u32,
                    raw: bytes.len() as u32,
                    crc: 0,
                    kind: Kind::Files,
                };
                let mut tx = Outgoing::new(meta, bytes, start);
                let mut sent = 0;
                let mut delay = Vec::new();
                let mut queued = 0u64;
                let mut late = 0;
                let mut expired = 0;
                let mut completed = 0;
                let audio = crate::audio::WIRE_KBPS;
                let rate = super::super::transfer_kbps(link - audio, false);
                for ms in 0..10_000 {
                    let active = copy && sent < 64;
                    let video = link - audio - if active { rate } else { 0 };
                    queued += u64::from(video + audio);
                    if active && ms % 4 == 0 {
                        let count = std::cell::Cell::new(0);
                        let now = start + Duration::from_millis(ms);
                        tx.burst(now, rate, false, &|_| count.set(count.get() + 1));
                        sent += count.get();
                        queued += count.get() as u64 * WIRE_BITS;
                        tx.ack(sent, 0, now);
                        if sent == 64 {
                            completed = ms;
                        }
                    }
                    queued = queued.saturating_sub(u64::from(link));
                    let wait = queued.div_ceil(u64::from(link));
                    if ms % 10 == 0 {
                        late += u32::from(wait > 20);
                    }
                    if ms % 16 == 0 {
                        expired += u32::from(wait > 50);
                    }
                    if ms % 100 == 0 {
                        delay.push(10 + wait);
                    }
                }
                delay.sort();
                println!("link={link} copy={copy} rtt95={}ms late={late} video_expired={expired} completed={completed}ms",delay[94]);
                assert_eq!((late, expired), (0, 0));
                assert_eq!(sent, if copy { 64 } else { 0 });
            }
        }
        assert!(super::super::transfer_kbps(500, true) * 1000 * 10 > WIRE_BITS as u32);
    }

    #[test]
    fn bounded_packets_recover_reordering_duplicates_loss_and_missing_ack() {
        let bytes: Vec<_> = (0..CHUNK * 170 + 13).map(|i| i as u8).collect();
        let meta = Meta {
            id: 9,
            base: 0,
            size: bytes.len() as u32,
            raw: bytes.len() as u32,
            crc: 0,
            kind: Kind::Files,
        };
        let mut now = Instant::now();
        let mut tx = Outgoing::new(meta, bytes.clone(), now);
        let mut rx = Incoming::new(meta, now);
        assert!(!rx.push(0, &[0; 2], now));
        assert!(!rx.push(u32::MAX as usize, &[], now));
        let mut done = false;
        for tick in 0..1500 {
            let packets = RefCell::new(Vec::new());
            tx.burst(now, 8000, false, &|p| packets.borrow_mut().push(p));
            for p in packets.into_inner().into_iter().rev() {
                let wire = ControlMessage::ClipboardSync {
                    session_id: 7,
                    packet: p,
                }
                .to_packet()
                .unwrap();
                assert!(wire.len() + 24 <= 1200);
                let ControlMessage::ClipboardSync {
                    packet: Packet::Data { index, bytes, .. },
                    ..
                } = ControlMessage::from_packet(&wire).unwrap()
                else {
                    panic!()
                };
                if tick == 0 && index == 0 {
                    continue;
                }
                done |= rx.push(index as usize, &bytes, now);
                assert!(!rx.push(index as usize, &bytes, now));
            }
            if done {
                break;
            }
            if tick % 3 != 0 {
                if let Packet::Ack { next, mask, .. } = rx.ack() {
                    tx.ack(next as usize, mask, now);
                }
            }
            now += Duration::from_millis(5);
        }
        assert!(done);
        assert_eq!(rx.bytes, bytes);
    }

    #[test]
    fn ack_at_end_stops_retransmits_and_rto_backs_off() {
        let now = Instant::now();
        let bytes = vec![5u8; CHUNK * 2 + 17];
        let meta = Meta {
            id: 2,
            base: 0,
            size: bytes.len() as u32,
            raw: bytes.len() as u32,
            crc: 0,
            kind: Kind::Text,
        };
        let mut tx = Outgoing::new(meta, bytes, now);
        let sent = RefCell::new(Vec::new());
        tx.burst(now, 0, false, &|p| sent.borrow_mut().push(p));
        assert!(sent.borrow().is_empty());

        tx.burst(now, 8000, false, &|p| sent.borrow_mut().push(p));
        assert_eq!(sent.borrow().len(), 1);
        sent.borrow_mut().clear();

        let t1 = now + Duration::from_millis(2);
        tx.burst(t1, 8000, false, &|p| sent.borrow_mut().push(p));
        assert_eq!(sent.borrow().len(), 1);
        sent.borrow_mut().clear();

        let t2 = now + Duration::from_millis(4);
        tx.burst(t2, 8000, false, &|p| sent.borrow_mut().push(p));
        assert_eq!(sent.borrow().len(), 1);
        sent.borrow_mut().clear();

        // Acknowledge chunks 1 and 2 via mask so only chunk 0 remains in flight.
        tx.ack(0, 0b110, t2);
        tx.burst(now + Duration::from_millis(129), 8000, false, &|p| {
            sent.borrow_mut().push(p)
        });
        assert!(sent.borrow().is_empty());

        let rtx1 = now + Duration::from_millis(131);
        tx.burst(rtx1, 8000, false, &|p| sent.borrow_mut().push(p));
        assert_eq!(sent.borrow().len(), 1);
        assert!(matches!(sent.borrow()[0], Packet::Data { index: 0, .. }));
        sent.borrow_mut().clear();

        // Second retransmit waits for doubled RTO (260ms, and slow floor is 350ms after loss).
        tx.burst(rtx1 + Duration::from_millis(699), 8000, false, &|p| {
            sent.borrow_mut().push(p)
        });
        assert!(sent.borrow().is_empty());
        tx.burst(rtx1 + Duration::from_millis(701), 8000, false, &|p| {
            sent.borrow_mut().push(p)
        });
        assert_eq!(sent.borrow().len(), 1);
        assert!(matches!(sent.borrow()[0], Packet::Data { index: 0, .. }));
        sent.borrow_mut().clear();

        let ack_time = rtx1 + Duration::from_millis(750);
        tx.ack(4, 0, ack_time);
        assert_eq!(tx.percent(), 0);
        tx.ack(3, 0, ack_time);
        assert_eq!(tx.percent(), 100);
        assert_eq!(tx.progress, ack_time);
        tx.ack(1, 0, ack_time + Duration::from_secs(1));
        assert_eq!(tx.percent(), 100);
        tx.burst(ack_time + Duration::from_secs(5), 8000, false, &|p| {
            sent.borrow_mut().push(p)
        });
        assert!(sent.borrow().is_empty());
    }

    #[test]
    fn incoming_boundary_indices_and_high_window_bit() {
        let now = Instant::now();
        let total = CHUNK * WINDOW + 11;
        let meta = Meta {
            id: 3,
            base: 0,
            size: total as u32,
            raw: total as u32,
            crc: 0,
            kind: Kind::Files,
        };
        let mut rx = Incoming::new(meta, now);
        assert!(!rx.push(WINDOW, &[1; CHUNK], now));
        assert!(!rx.push(WINDOW - 1, &[9; CHUNK], now));
        assert!(matches!(
            rx.ack(),
            Packet::Ack {
                next: 0,
                mask,
                ..
            } if mask == (1u64 << (WINDOW - 1))
        ));
        assert!(!rx.push(WINDOW + 1, &[1; 11], now));
        for i in 0..WINDOW - 1 {
            assert!(!rx.push(i, &[i as u8; CHUNK], now));
        }
        assert!(matches!(
            rx.ack(),
            Packet::Ack {
                next,
                mask: 0,
                ..
            } if next == WINDOW as u32
        ));
        assert!(!rx.push(WINDOW, &[1; 10], now));
        assert!(!rx.push(WINDOW, &[1; 12], now));
        assert!(rx.push(WINDOW, &[7; 11], now));
        assert_eq!(rx.percent(), 100);
        assert_eq!(rx.bytes.len(), total);
        assert_eq!(rx.bytes[(WINDOW - 1) * CHUNK], 9);
        assert_eq!(rx.bytes[WINDOW * CHUNK], 7);
    }

    #[test]
    #[ignore = "uses a hardware H.264 MFT on synthetic video"]
    fn shaped_clipboard_with_video() {
        use host_encode::{EncoderFactory, InputFormat, MftFactory, Settings};
        use std::collections::VecDeque;
        use windows::{
            core::Interface,
            Win32::Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
                Direct3D11::*,
                Dxgi::Common::*,
            },
        };
        const W: u32 = 640;
        const H: u32 = 360;
        let mut device = None;
        let mut texture = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            Format: DXGI_FORMAT_NV12,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        // SAFETY: A private device with a protected immediate context is shared with the MFT worker.
        let (device, ctx) = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let device = device.unwrap();
            let ctx = device.GetImmediateContext().unwrap();
            let _ = ctx
                .cast::<ID3D11Multithread>()
                .unwrap()
                .SetMultithreadProtected(true);
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .unwrap();
            (device, ctx)
        };
        let texture = texture.unwrap();
        let mut pixels = vec![128u8; (W * H * 3 / 2) as usize];
        let audio = crate::audio::WIRE_KBPS;
        for link in [1000u32, 3000, 10000] {
            let rate = super::super::transfer_kbps(link - audio, false);
            for copy in [false, true] {
                let start = Instant::now();
                let bytes = vec![1; 64 * CHUNK];
                let meta = Meta {
                    id: 1,
                    base: 0,
                    size: bytes.len() as u32,
                    raw: bytes.len() as u32,
                    crc: 0,
                    kind: Kind::Files,
                };
                let mut tx = Outgoing::new(meta, bytes, start);
                let mut rx = Incoming::new(meta, start);
                let mut acks = VecDeque::new();
                let mut done = None;
                let mut delay = Vec::new();
                let mut queued = 0u64;
                let mut late = 0;
                let mut idrs = 0;
                let mut expired = 0;
                let mut refresh = true;
                let mut allow_refresh = 0;
                let pacer = core_transport::PacketPacer::default();
                let mut packets_due = VecDeque::new();
                let mut first_arrival = 0;
                let mut video = Vec::new();
                let settings = Settings {
                    codec: core_protocol::VideoCodec::H264,
                    bitrate_kbps: video_payload_kbps(
                        link - audio - if copy { rate } else { 0 },
                        30,
                    ),
                    fps: 30,
                };
                let mut encoder = MftFactory::Hardware
                    .open(&device, (W, H), InputFormat::Nv12, settings)
                    .unwrap();
                let mut frame = 0;
                for ms in 0..10000 {
                    let now = start + Duration::from_millis(ms);
                    while acks.front().is_some_and(|&(at, _, _)| at <= ms) {
                        let (_, next, mask) = acks.pop_front().unwrap();
                        tx.ack(next, mask, now);
                    }
                    delay.push(10 + queued.div_ceil(link as u64));
                    if ms % 100 == 0 {
                        queued += 800;
                    }
                    if ms % 10 == 0 {
                        late += u32::from(queued > 20 * link as u64);
                        queued += u64::from(audio) * 10;
                    }
                    if ms == frame * 1000 / 30 {
                        for (i, pixel) in pixels[..(W * H) as usize].iter_mut().enumerate() {
                            *pixel = if ((i as u64 % W as u64 + frame * 4) / 64
                                + i as u64 / (W as u64 * 40))
                                .is_multiple_of(2)
                            {
                                60
                            } else {
                                180
                            };
                        }
                        // SAFETY: The texture is updated between synchronous submissions. Both planes are initialized.
                        unsafe {
                            ctx.UpdateSubresource(&texture, 0, None, pixels.as_ptr().cast(), W, 0);
                        }
                        let (idr, _) = encoder.encode(&texture, refresh, true, &mut video).unwrap();
                        idrs += u32::from(idr);
                        let payload = core_protocol::DEFAULT_MAX_PAYLOAD_SIZE;
                        let count = video.len().div_ceil(payload);
                        let schedule = pacer.calculate_burst_schedule(count, settings.fps);
                        for (i, chunk) in video.chunks(payload).enumerate() {
                            let at = ms
                                + schedule
                                    .deadline_offset(i / schedule.burst_size)
                                    .as_millis() as u64;
                            packets_due.push_back((
                                at,
                                (chunk.len() + 112) as u64 * 8,
                                i == 0,
                                i + 1 == count,
                            ));
                        }
                        refresh = false;
                        frame += 1;
                    }
                    while packets_due.front().is_some_and(|&(at, ..)| at <= ms) {
                        let (_, bits, first, last) = packets_due.pop_front().unwrap();
                        queued += bits;
                        let arrival = ms + 5 + queued.div_ceil(link as u64);
                        if first {
                            first_arrival = arrival;
                        }
                        if last && arrival - first_arrival > 50 {
                            expired += 1;
                            if ms >= allow_refresh {
                                refresh = true;
                                allow_refresh =
                                    ms + (2 * delay.last().unwrap() + 30).clamp(60, 200);
                            }
                        }
                    }
                    if copy && done.is_none() && ms % 4 == 0 {
                        let packets = RefCell::new(Vec::new());
                        tx.burst(now, rate, false, &|p| packets.borrow_mut().push(p));
                        for packet in packets.into_inner() {
                            let Packet::Data { index, bytes, .. } = packet else {
                                unreachable!()
                            };
                            queued += WIRE_BITS;
                            let arrival = ms + 5 + queued.div_ceil(link as u64);
                            if rx.push(
                                index as usize,
                                &bytes,
                                start + Duration::from_millis(arrival),
                            ) {
                                done = Some(arrival);
                                encoder
                                    .reconfigure(Settings {
                                        bitrate_kbps: video_payload_kbps(link - audio, 30),
                                        ..settings
                                    })
                                    .unwrap();
                            }
                            if let Packet::Ack { next, mask, .. } = rx.ack() {
                                acks.push_back((arrival + 5, next as usize, mask));
                            }
                        }
                    }
                    queued = queued.saturating_sub(link as u64);
                }
                delay.sort();
                println!("link={link} copy={copy} rtt95={}ms late={late}/1000 IDR={idrs}/{frame} expired={expired} completed={done:?}ms",delay[9499]);
                assert!(delay[9499] < 130);
                assert_eq!(frame, 300);
                assert!(idrs >= 1);
                assert_eq!(done.is_some(), copy);
                if copy {
                    assert!(done.unwrap() <= 10000);
                    assert!(rx.bytes.iter().all(|&b| b == 1));
                }
            }
        }
    }
}
