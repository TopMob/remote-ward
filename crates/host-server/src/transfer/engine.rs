use super::*;
use std::io;
use storage::{Sink, Source};
use window::{Receiver, Sender};

enum Flow {
    Idle,
    Offering(Source, Instant),
    Waiting(Offer),
    Sending(Sender),
    Receiving(Receiver),
}

pub(super) struct Engine {
    flow: Flow,
    next_id: u64,
    last_peer: u64,
    refused: u64,
    receipt: Packet,
    pub view: View,
    started: Instant,
    measured: Instant,
    measured_bytes: u64,
}

impl Engine {
    pub fn pending_id(&self) -> u64 {
        self.next_id
    }
    pub fn new(host: bool, now: Instant) -> Self {
        Self {
            flow: Flow::Idle,
            next_id: if host { 2 } else { 1 },
            last_peer: 0,
            refused: 0,
            receipt: Packet::Cancel,
            view: View {
                phase: if host {
                    Phase::Ready
                } else {
                    Phase::Connecting
                },
                ..Default::default()
            },
            started: now,
            measured: now,
            measured_bytes: 0,
        }
    }

    fn begin(&mut self, id: u64, offer: &Offer, phase: Phase, now: Instant) {
        self.view = View {
            phase,
            id,
            name: offer.name.clone(),
            total: offer.bytes,
            entries: offer.entries,
            directory: offer.directory,
            ..Default::default()
        };
        self.started = now;
        self.measured = now;
        self.measured_bytes = 0;
    }

    fn finish(&mut self, phase: Phase) {
        if self.view.id == self.last_peer {
            self.receipt = match phase {
                Phase::Complete => Packet::Done,
                Phase::Refused => Packet::Refuse,
                _ => Packet::Cancel,
            };
        }
        self.flow = Flow::Idle;
        self.view.phase = phase;
        self.view.stalled = false;
        self.view.speed = 0;
        if phase == Phase::Complete {
            self.view.done = self.view.total;
        }
    }

    pub fn stop(&mut self, phase: Phase, send: &impl Fn(u64, Packet)) {
        if !matches!(self.flow, Flow::Idle) {
            let packet = if phase == Phase::Refused {
                Packet::Refuse
            } else {
                Packet::Cancel
            };
            for _ in 0..3 {
                send(self.view.id, packet.clone());
            }
        }
        self.finish(phase);
    }

    pub fn command(
        &mut self,
        cmd: Command,
        now: Instant,
        live: &impl Fn() -> bool,
        send: &impl Fn(u64, Packet),
    ) -> io::Result<()> {
        match cmd {
            Command::Send(path) if self.view.phase.available() => {
                let id = self.next_id;
                self.next_id += 2;
                self.view = View {
                    phase: Phase::Scanning,
                    id,
                    ..Default::default()
                };
                let source = Source::new(path, live)?;
                self.begin(id, &source.offer, Phase::Offering, now);
                self.flow = Flow::Offering(source, now);
            }
            Command::Accept(id, path) if id == self.view.id => {
                if let Flow::Waiting(offer) = &self.flow {
                    let sink = Sink::new(&path, offer.clone())?;
                    self.flow = Flow::Receiving(Receiver::new(sink, now));
                    self.view.phase = Phase::Receiving;
                    self.measured = now;
                    send(id, Packet::Accept);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn packet(
        &mut self,
        id: u64,
        packet: Packet,
        now: Instant,
        live: &impl Fn() -> bool,
        send: &impl Fn(u64, Packet),
    ) -> io::Result<()> {
        if let Packet::Offer(o) = packet {
            if id % 2 == self.next_id % 2
                || id < self.last_peer
                || !crate::clipboard::safe_name(&o.name)
            {
                return Ok(());
            }
            if id == self.last_peer {
                if self.view.id == id && matches!(self.flow, Flow::Receiving(_)) {
                    send(id, Packet::Accept);
                } else if self.view.id != id || !matches!(self.flow, Flow::Waiting(_)) {
                    send(id, self.receipt.clone());
                }
                return Ok(());
            }
            if id <= self.refused || !self.view.phase.available() {
                self.refused = self.refused.max(id);
                send(id, Packet::Refuse);
                return Ok(());
            }
            self.last_peer = id;
            self.begin(id, &o, Phase::Waiting, now);
            self.flow = Flow::Waiting(o);
            return Ok(());
        }
        if matches!(packet, Packet::Cancel) && id % 2 != self.next_id % 2 && id > self.last_peer {
            self.refused = self.refused.max(id);
            return Ok(());
        }
        if id == self.last_peer
            && matches!(packet, Packet::Chunk { .. })
            && (id != self.view.id || matches!(self.flow, Flow::Idle))
        {
            send(id, self.receipt.clone());
            return Ok(());
        }
        if id != self.view.id || matches!(self.flow, Flow::Idle) {
            return Ok(());
        }
        match (&mut self.flow, packet) {
            (Flow::Offering(..), Packet::Accept) => {
                let Flow::Offering(source, _) = std::mem::replace(&mut self.flow, Flow::Idle)
                else {
                    unreachable!()
                };
                self.flow = Flow::Sending(Sender::new(source, now));
                self.view.phase = Phase::Sending;
                self.measured = now;
            }
            (Flow::Offering(..), Packet::Refuse) => self.finish(Phase::Refused),
            (Flow::Sending(tx), Packet::Ack { next, mask }) => {
                tx.ack(next, mask, now);
                self.view.done = tx.done;
            }
            (Flow::Sending(tx), Packet::Done) if tx.ended => self.finish(Phase::Complete),
            (Flow::Receiving(rx), Packet::Chunk { index, block }) => {
                let response = rx.receive(index, block, now, live)?;
                self.view.done = rx.done;
                if matches!(response, Packet::Done) {
                    self.finish(Phase::Complete);
                }
                send(id, response);
            }
            (_, Packet::Cancel) => self.finish(Phase::Cancelled),
            _ => {}
        }
        Ok(())
    }

    pub fn tick(
        &mut self,
        now: Instant,
        allowance: usize,
        send: &impl Fn(u64, Packet),
    ) -> io::Result<usize> {
        let mut count = 0;
        let expired = match &mut self.flow {
            Flow::Idle => return Ok(0),
            Flow::Offering(source, next) => {
                if now >= *next {
                    send(self.view.id, Packet::Offer(source.offer.clone()));
                    *next = now + Duration::from_secs(1);
                }
                now.duration_since(self.started) >= Duration::from_secs(125)
            }
            Flow::Waiting(_) => now.duration_since(self.started) >= Duration::from_secs(120),
            Flow::Sending(tx) => {
                for _ in 0..allowance {
                    let Some(packet) = tx.next(now)? else { break };
                    send(self.view.id, packet);
                    count += 1;
                }
                now.duration_since(tx.last) >= Duration::from_secs(60)
            }
            Flow::Receiving(rx) => now.duration_since(rx.last) >= Duration::from_secs(60),
        };
        let dt = now.duration_since(self.measured);
        if dt >= Duration::from_millis(500) {
            self.view.speed =
                ((self.view.done - self.measured_bytes) as f64 / dt.as_secs_f64()) as u64;
            self.measured_bytes = self.view.done;
            self.measured = now;
        }
        if expired {
            self.stop(Phase::Timeout, send);
        }
        Ok(count)
    }
}
