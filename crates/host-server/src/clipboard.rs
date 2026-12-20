mod payload;
mod transfer;
use clipboard_win::{seq_num, Monitor};
use core_protocol::{
    ClipboardKind as Kind, ClipboardMeta as Meta, ClipboardPacket as Packet, ControlMessage,
};
use core_transport::secure::Control;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use transfer::{Incoming, Outgoing};

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    #[default]
    Waiting,
    Ready,
    Preparing,
    Sending(u32),
    Receiving(u32),
    Complete,
    Skipped,
    Cancelled,
    Failed,
}

impl Status {
    pub fn busy(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Sending(_) | Self::Receiving(_)
        )
    }
}

#[derive(Default)]
pub struct Progress {
    status: parking_lot::Mutex<Status>,
    pub files: AtomicBool,
    cancel: AtomicBool,
    stop: AtomicBool,
    local: std::sync::atomic::AtomicU32,
}
impl Progress {
    pub fn status(&self) -> Status {
        *self.status.lock()
    }
    pub fn pending_copy(&self) -> bool {
        let status = self.status();
        status.busy()
            || (status != Status::Waiting
                && seq_num().is_some_and(|seq| seq.get() != self.local.load(Ordering::Acquire)))
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release)
    }
    fn set(&self, value: Status) {
        *self.status.lock() = value;
    }
}

pub struct SharedExchange {
    tx: mpsc::SyncSender<Packet>,
    pub progress: Arc<Progress>,
}
impl Drop for SharedExchange {
    fn drop(&mut self) {
        self.progress.stop.store(true, Ordering::Release);
    }
}

impl SharedExchange {
    pub fn start(
        socket: Arc<Control>,
        addr: SocketAddr,
        session_id: u64,
        files: bool,
        active: impl Fn() -> bool + Send + 'static,
        congested: impl Fn() -> bool + Send + 'static,
    ) -> Self {
        let runtime = tokio::runtime::Handle::current();
        let (tx, rx) = mpsc::sync_channel(128);
        let progress = Arc::new(Progress::default());
        let worker = progress.clone();
        let result = std::thread::Builder::new()
            .name("clipboard-sync".into())
            .spawn(move || {
                let live = || !worker.stop.load(Ordering::Acquire) && active();
                let send = |packet| {
                    if !live() {
                        return;
                    }
                    if let Ok(bytes) =
                        (ControlMessage::ClipboardSync { session_id, packet }).to_packet()
                    {
                        let _ = runtime.block_on(socket.send_session(session_id, &bytes, addr));
                    }
                };
                let mut monitor = Monitor::new().ok();
                let mut state = Exchange::default();
                let mut announce = Instant::now();
                let mut scan = Instant::now();
                while !worker.stop.load(Ordering::Acquire) {
                    let wait = if state.tx.is_some() { 4 } else { 30 };
                    let first = match rx.recv_timeout(Duration::from_millis(wait)) {
                        Ok(p) => Some(p),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                    };
                    let now = Instant::now();
                    if !live()
                        || state
                            .peer
                            .is_some_and(|at| now.duration_since(at) > Duration::from_secs(4))
                    {
                        if state.peer.take().is_some() {
                            state.abort(&send);
                            worker.files.store(false, Ordering::Release);
                            worker.set(Status::Waiting);
                        }
                        if !live() {
                            continue;
                        }
                    }
                    if now >= announce {
                        send(Packet::Hello {
                            files,
                            revision: state.revision,
                        });
                        announce = now
                            + Duration::from_millis(if state.peer.is_some() { 1000 } else { 250 });
                    }
                    let changed = monitor
                        .as_mut()
                        .is_none_or(|m| m.try_recv().unwrap_or(true));
                    if worker.cancel.swap(false, Ordering::AcqRel) {
                        state.abort(&send);
                        worker.set(Status::Cancelled);
                    }
                    if state.peer.is_some()
                        && (changed || now >= scan || state.rx.is_some() || state.tx.is_some())
                    {
                        scan = now + Duration::from_millis(500);
                        if let Some(seq) = seq_num().filter(|n| Some(*n) != state.local) {
                            state.abort(&send);
                            state.revision += 1;
                            state.local = Some(seq);
                            worker.set(Status::Preparing);
                            worker.local.store(seq.get(), Ordering::Release);
                            let item = payload::snapshot(seq, worker.files.load(Ordering::Acquire))
                                .and_then(|(kind, data)| {
                                    payload::pack(kind, data, state.revision, state.seen)
                                });
                            if let Some((meta, bytes)) =
                                item.filter(|_| seq_num() == Some(seq) && live())
                            {
                                state.tx = Some(Outgoing::new(meta, bytes, Instant::now()));
                                worker.set(Status::Sending(0));
                            } else {
                                worker.set(Status::Skipped);
                                send(Packet::Hello {
                                    files,
                                    revision: state.revision,
                                });
                            }
                        }
                    }
                    let mut ack = false;
                    for packet in first.into_iter().chain(rx.try_iter().take(63)) {
                        if !live() {
                            break;
                        }
                        match packet {
                            Packet::Hello {
                                files: remote,
                                revision,
                            } => {
                                if state.peer.is_none() {
                                    state.local = seq_num();
                                    worker.local.store(
                                        state.local.map_or(0, NonZeroU32::get),
                                        Ordering::Release,
                                    );
                                    worker.set(Status::Ready);
                                    send(Packet::Hello {
                                        files,
                                        revision: state.revision,
                                    });
                                }
                                state.peer = Some(Instant::now());
                                worker.files.store(files && remote, Ordering::Release);
                                state.seen = state.seen.max(revision);
                                if state.rx.as_ref().is_some_and(|r| r.meta.id < revision) {
                                    state.abort(&send);
                                    worker.set(Status::Cancelled);
                                }
                            }
                            _ if state.peer.is_none() => {}
                            Packet::Data { meta, index, bytes } => {
                                state.receive(meta, index, &bytes, &worker, &live, &send);
                                ack = true;
                            }
                            Packet::Ack { id, next, mask } => {
                                if let Some(tx) = state.tx.as_mut().filter(|tx| tx.meta.id == id) {
                                    tx.ack(next as usize, mask, Instant::now());
                                    worker.set(Status::Sending(tx.percent()));
                                }
                            }
                            Packet::Done { id, accepted } => {
                                if state.tx.as_ref().is_some_and(|tx| tx.meta.id == id) {
                                    state.tx = None;
                                    worker.set(if accepted {
                                        Status::Complete
                                    } else {
                                        Status::Failed
                                    });
                                }
                            }
                            Packet::Cancel { id } => {
                                if state.rx.as_ref().is_some_and(|r| r.meta.id == id) {
                                    state.rx = None;
                                    worker.set(Status::Cancelled);
                                }
                                if id > state.finished.0 {
                                    state.finished = (id, false);
                                }
                                state.seen = state.seen.max(id);
                            }
                        }
                    }
                    if ack {
                        if let Some(rx) = &state.rx {
                            send(rx.ack());
                        }
                    }
                    if state
                        .tx
                        .as_ref()
                        .is_some_and(|t| t.progress.elapsed() > Duration::from_secs(10))
                        || state
                            .rx
                            .as_ref()
                            .is_some_and(|r| r.progress.elapsed() > Duration::from_secs(10))
                    {
                        state.abort(&send);
                        worker.set(Status::Failed);
                    }
                    if !worker.cancel.load(Ordering::Acquire) {
                        if let Some(tx) = &mut state.tx {
                            tx.burst(Instant::now(), congested(), &send);
                        }
                    }
                }
            });
        if result.is_err() {
            progress.set(Status::Failed);
        }
        Self { tx, progress }
    }
    pub fn receive(&self, packet: Packet) {
        let _ = self.tx.try_send(packet);
    }
}

#[derive(Default)]
struct Exchange {
    local: Option<NonZeroU32>,
    peer: Option<Instant>,
    revision: u64,
    seen: u64,
    finished: (u64, bool),
    tx: Option<Outgoing>,
    rx: Option<Incoming>,
}

impl Exchange {
    fn abort(&mut self, send: &impl Fn(Packet)) {
        if let Some(tx) = self.tx.take() {
            send(Packet::Cancel { id: tx.meta.id });
        }
        if let Some(rx) = self.rx.take() {
            let id = rx.meta.id;
            self.finished = (id, false);
            send(Packet::Done {
                id,
                accepted: false,
            });
        }
    }

    fn receive(
        &mut self,
        meta: Meta,
        index: u32,
        bytes: &[u8],
        worker: &Progress,
        live: &impl Fn() -> bool,
        send: &impl Fn(Packet),
    ) {
        let id = meta.id;
        let done = |accepted| send(Packet::Done { id, accepted });
        if id <= self.finished.0 || id < self.seen {
            done(self.finished == (id, true));
            return;
        }
        let files = worker.files.load(Ordering::Acquire);
        self.seen = id;
        if !payload::allowed(meta, files)
            || meta.base != self.revision
            || self.local != seq_num()
            || self.tx.is_some()
            || worker.cancel.load(Ordering::Acquire)
        {
            self.finished = (id, false);
            if self.rx.take().is_some() {
                worker.set(Status::Failed);
            }
            done(false);
            return;
        }
        if self.rx.as_ref().is_some_and(|r| r.meta.id != id) {
            self.rx = None;
        }
        let rx = self
            .rx
            .get_or_insert_with(|| Incoming::new(meta, Instant::now()));
        if meta != rx.meta {
            return;
        }
        if !rx.push(index as usize, bytes, Instant::now()) {
            worker.set(Status::Receiving(rx.percent()));
            return;
        }
        worker.set(Status::Receiving(100));
        let input = self.rx.take().unwrap();
        let result = payload::unpack(meta, input.bytes, files).and_then(|raw| {
            payload::publish(meta.kind, &raw, self.local, || {
                live() && !worker.cancel.load(Ordering::Acquire)
            })
        });
        self.finished = (id, result.is_some());
        if let Some(seq) = result {
            self.local = Some(seq);
            worker.local.store(seq.get(), Ordering::Release);
            worker.set(Status::Complete);
        } else {
            worker.set(Status::Failed);
        }
        done(result.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_current_ack_clears_pending_and_old_updates_are_ignored() {
        let mut state = Exchange {
            revision: 3,
            finished: (5, true),
            ..Default::default()
        };
        let (meta, bytes) = payload::pack(Kind::Text, b"new".to_vec(), 3, 0).unwrap();
        state.tx = Some(Outgoing::new(meta, bytes, Instant::now()));
        let worker = Progress::default();
        for id in [4, 6] {
            state.receive(
                Meta {
                    id,
                    base: 2,
                    ..meta
                },
                0,
                b"old",
                &worker,
                &|| true,
                &|packet| {
                    assert!(matches!(
                        packet,
                        Packet::Done {
                            accepted: false,
                            ..
                        }
                    ))
                },
            );
        }
        assert!(state.tx.is_some());
        assert!(state.rx.is_none());
        state.abort(&|p| assert!(matches!(p, Packet::Cancel { id: 3 })));
        assert!(state.tx.is_none());
    }
    #[test]
    fn unicode_fits_control_datagram() {
        let text = "Я".repeat(550);
        let msg = ControlMessage::Clipboard {
            session_id: 7,
            serial: 1,
            ack: 0,
            text: Some(text.clone()),
        };
        let bytes = msg.to_packet().unwrap();
        assert!(bytes.len() < 1200);
        assert!(
            matches!(ControlMessage::from_packet(&bytes).unwrap(),ControlMessage::Clipboard{session_id:7,text:Some(value),..} if value==text)
        );
    }
}
