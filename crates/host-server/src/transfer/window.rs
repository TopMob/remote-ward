use super::storage::{Sink, Source};
use core_protocol::transfer::*;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};

fn bytes(block: &Block) -> u64 {
    match block {
        Block::Data(data) => data.len() as u64,
        _ => 0,
    }
}

struct Pending {
    block: Block,
    sent: Instant,
    received: bool,
}

pub(super) struct Sender {
    source: Source,
    pending: VecDeque<Pending>,
    base: u64,
    pub done: u64,
    pub last: Instant,
    pub ended: bool,
}

impl Sender {
    pub fn new(source: Source, now: Instant) -> Self {
        Self {
            source,
            pending: VecDeque::new(),
            base: 0,
            done: 0,
            last: now,
            ended: false,
        }
    }

    pub fn ack(&mut self, next: u64, mask: u64, now: Instant) {
        if next < self.base || next > self.base + self.pending.len() as u64 - u64::from(self.ended)
        {
            return;
        }
        while self.base < next {
            self.done += bytes(&self.pending.pop_front().unwrap().block);
            self.base += 1;
            self.last = now;
        }
        for (i, p) in self.pending.iter_mut().enumerate().skip(1) {
            if mask & (1 << i) != 0 && !matches!(p.block, Block::End(_)) {
                p.received = true;
            }
        }
    }

    pub fn next(&mut self, now: Instant) -> io::Result<Option<Packet>> {
        for (i, p) in self.pending.iter_mut().enumerate() {
            if !p.received && now.saturating_duration_since(p.sent) >= Duration::from_millis(250) {
                p.sent = now;
                return Ok(Some(Packet::Chunk {
                    index: self.base + i as u64,
                    block: p.block.clone(),
                }));
            }
        }
        if self.pending.len() == WINDOW || self.ended {
            return Ok(None);
        }
        let block = self.source.read()?;
        self.ended = matches!(block, Block::End(_));
        let index = self.base + self.pending.len() as u64;
        self.pending.push_back(Pending {
            block: block.clone(),
            sent: now,
            received: false,
        });
        Ok(Some(Packet::Chunk { index, block }))
    }
}

pub(super) struct Receiver {
    sink: Sink,
    waiting: BTreeMap<u64, Block>,
    next: u64,
    pub done: u64,
    pub last: Instant,
}

impl Receiver {
    pub fn new(sink: Sink, now: Instant) -> Self {
        Self {
            sink,
            waiting: BTreeMap::new(),
            next: 0,
            done: 0,
            last: now,
        }
    }

    pub fn receive(
        &mut self,
        index: u64,
        block: Block,
        now: Instant,
        live: &impl Fn() -> bool,
    ) -> io::Result<Packet> {
        if (self.next..self.next + WINDOW as u64).contains(&index) {
            self.waiting.entry(index).or_insert(block);
            while let Some(block) = self.waiting.remove(&self.next) {
                let count = bytes(&block);
                if self.sink.write(block, live)? {
                    return Ok(Packet::Done);
                }
                self.done += count;
                self.next += 1;
                self.last = now;
            }
        }
        let mask = self
            .waiting
            .keys()
            .fold(0, |mask, index| mask | (1 << (index - self.next)));
        Ok(Packet::Ack {
            next: self.next,
            mask,
        })
    }
}

#[test]
fn thirty_mib_with_loss_reordering_and_duplicate_acks() -> io::Result<()> {
    use std::fs;
    use std::io::Write;
    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;
    let file = src.path().join("archive.zst");
    let mut archive = zstd::Encoder::new(fs::File::create(&file)?, 1)?;
    let mut random = vec![0; 65536];
    let mut hash = blake3::Hasher::new();
    for _ in 0..480 {
        getrandom::getrandom(&mut random).unwrap();
        hash.update(&random);
        archive.write_all(&random)?;
    }
    archive.finish()?;
    let source = Source::new(file, || true)?;
    let mut now = Instant::now();
    let mut rx = Receiver::new(Sink::new(dst.path(), source.offer.clone())?, now);
    let mut tx = Sender::new(source, now);
    for round in 0..2000 {
        let mut batch = Vec::new();
        while let Some(p) = tx.next(now)? {
            batch.push(p);
        }
        assert!(tx.pending.len() <= WINDOW);
        for p in batch.into_iter().rev() {
            let Packet::Chunk { index, block } = p else {
                unreachable!()
            };
            if round % 2 == 0 && index % 17 == 0 {
                continue;
            }
            let ack = rx.receive(index, block, now, &|| true)?;
            assert!(rx.waiting.len() < WINDOW);
            if let Packet::Ack { next, mask } = ack {
                if index % 13 != 0 || round % 2 != 0 {
                    tx.ack(next, mask, now);
                    tx.ack(next, mask, now);
                }
            } else {
                assert!(matches!(ack, Packet::Done));
                let file = fs::File::open(dst.path().join("archive.zst"))?;
                let mut hasher = blake3::Hasher::new();
                io::copy(&mut zstd::Decoder::new(file)?, &mut hasher)?;
                assert_eq!(hash.finalize(), hasher.finalize());
                return Ok(());
            }
        }
        now += Duration::from_millis(300);
    }
    panic!("transfer stalled")
}
