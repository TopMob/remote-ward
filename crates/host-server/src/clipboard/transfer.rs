use super::{Meta, Packet};
use std::time::{Duration, Instant};

const CHUNK: usize = 1080;
const WINDOW: usize = 64;
const WIRE_BITS: u64 = 1280 * 8;

pub(super) struct Outgoing {
    pub meta: Meta,
    bytes: Vec<u8>,
    sent: Vec<Option<Instant>>,
    next: usize,
    mask: u64,
    pub progress: Instant,
    last_loss: Option<Instant>,
    pace: Instant,
}

impl Outgoing {
    pub fn new(meta: Meta, bytes: Vec<u8>, now: Instant) -> Self {
        Self {
            meta,
            sent: vec![None; bytes.len().div_ceil(CHUNK)],
            bytes,
            next: 0,
            mask: 0,
            progress: now,
            last_loss: None,
            pace: now,
        }
    }
    pub fn percent(&self) -> u32 {
        (self.next * 100 / self.sent.len()) as u32
    }
    pub fn ack(&mut self, next: usize, mask: u64, now: Instant) {
        if next < self.next || next >= self.sent.len() {
            return;
        }
        if next > self.next {
            self.mask = 0;
            self.next = next;
            self.progress = now;
        }
        self.mask |= mask & !1;
    }
    pub fn burst(&mut self, now: Instant, kbps: u32, congested: bool, send: &impl Fn(Packet)) {
        if now < self.pace {
            return;
        }
        let slow = congested
            || self
                .last_loss
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1));
        let rate = if slow { kbps.min(1000) } else { kbps };
        let interval = Duration::from_micros((WIRE_BITS * 1000).div_ceil(u64::from(rate.max(1))));
        self.pace = self
            .pace
            .max(now - interval.min(Duration::from_millis(4)) * 3);
        let mut budget = if slow { 1 } else { 4 };
        for i in self.next..self.sent.len().min(self.next + WINDOW) {
            if self.mask & (1 << (i - self.next)) != 0 {
                continue;
            }
            if let Some(at) = self.sent[i] {
                if now.duration_since(at) < Duration::from_millis(if slow { 350 } else { 130 }) {
                    continue;
                }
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
            bytes: vec![0; meta.size as usize],
            next: 0,
            mask: 0,
            progress: now,
        }
    }
    pub fn percent(&self) -> u32 {
        (self.next * 100 / self.bytes.len().div_ceil(CHUNK)) as u32
    }
    pub fn push(&mut self, index: usize, bytes: &[u8], now: Instant) -> bool {
        if index < self.next || index >= self.next + WINDOW {
            return false;
        }
        let start = index * CHUNK;
        let bit = 1 << (index - self.next);
        if self.mask & bit != 0
            || start >= self.bytes.len()
            || bytes.len() != CHUNK.min(self.bytes.len() - start)
        {
            return false;
        }
        self.bytes[start..start + bytes.len()].copy_from_slice(bytes);
        self.mask |= bit;
        self.progress = now;
        while self.mask & 1 != 0 {
            self.mask >>= 1;
            self.next += 1;
        }
        self.next * CHUNK >= self.bytes.len()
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
    use crate::clipboard::Kind;
    use core_protocol::ControlMessage;
    use std::cell::RefCell;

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
}
