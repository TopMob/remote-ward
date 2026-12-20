use super::{Meta, Packet};
use std::time::{Duration, Instant};

const CHUNK: usize = 1080;
const WINDOW: usize = 64;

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
    pub fn burst(&mut self, now: Instant, congested: bool, send: &impl Fn(Packet)) {
        if now < self.pace {
            return;
        }
        let slow = congested
            || self
                .last_loss
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1));
        let mut budget = if slow { 1 } else { 4 };
        self.pace = now + Duration::from_millis(if slow { 8 } else { 4 });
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
            if budget == 0 {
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
            tx.burst(now, false, &|p| packets.borrow_mut().push(p));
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
