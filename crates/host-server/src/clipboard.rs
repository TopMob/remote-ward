mod payload;
pub(crate) use payload::safe_name;
mod transfer;
use clipboard_win::{seq_num, Monitor};
use core_protocol::{
    ClipboardKind as Kind, ClipboardMeta as Meta, ClipboardPacket as Packet, ControlMessage,
};
use core_transport::secure::Control;
use payload::{Marker, Snapshot};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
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
    local: AtomicU32,
    sent: AtomicU32,
    received: AtomicU32,
    suppressed: AtomicU32,
}
impl Progress {
    pub fn counts(&self) -> (u32, u32, u32) {
        (
            self.sent.load(Ordering::Relaxed),
            self.received.load(Ordering::Relaxed),
            self.suppressed.load(Ordering::Relaxed),
        )
    }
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

pub fn transfer_kbps(available: u32, congested: bool) -> u32 {
    (available / if congested { 50 } else { 10 }).clamp(16, 8_000)
}

impl SharedExchange {
    pub fn start(
        socket: Arc<Control>,
        addr: SocketAddr,
        session_id: u64,
        files: bool,
        active: impl Fn() -> bool + Send + 'static,
        budget: impl Fn(bool) -> (u32, bool) + Send + 'static,
    ) -> Self {
        Self::start_with_access(socket, addr, session_id, files, active, || true, budget)
    }

    pub fn start_with_access(
        socket: Arc<Control>,
        addr: SocketAddr,
        session_id: u64,
        files: bool,
        active: impl Fn() -> bool + Send + 'static,
        allow_new: impl Fn() -> bool + Send + 'static,
        budget: impl Fn(bool) -> (u32, bool) + Send + 'static,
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
                            let snapshot = if allow_new() {
                                payload::snapshot(
                                    seq,
                                    worker.files.load(Ordering::Acquire),
                                    state.marker,
                                )
                            } else {
                                Some(Snapshot::Unsupported)
                            };
                            if let Some(snapshot) = snapshot {
                                state.observe(seq, snapshot, &worker, files, &send, || {
                                    seq_num() == Some(seq) && live() && allow_new()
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
                                    state.marker = None;
                                    state.content = None;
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
                                if !state.accepts_data(meta.id, allow_new()) {
                                    if meta.id >= state.seen {
                                        state.seen = meta.id;
                                        state.finished = (meta.id, false);
                                        if state.rx.take().is_some() {
                                            worker.set(Status::Cancelled);
                                        }
                                    }
                                    send(Packet::Done {
                                        id: meta.id,
                                        accepted: false,
                                    });
                                    continue;
                                }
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
                                state.complete(id, accepted, &worker);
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
                    let (kbps, slow) = budget(state.tx.is_some());
                    if !worker.cancel.load(Ordering::Acquire) {
                        if let Some(tx) = &mut state.tx {
                            tx.burst(Instant::now(), kbps, slow, &send);
                        }
                    }
                }
                budget(false);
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
    marker: Option<Marker>,
    content: Option<(Kind, blake3::Hash, u64)>,
    peer: Option<Instant>,
    revision: u64,
    seen: u64,
    finished: (u64, bool),
    tx: Option<Outgoing>,
    rx: Option<Incoming>,
}

impl Exchange {
    fn accepts_data(&self, id: u64, allow_new: bool) -> bool {
        allow_new || id <= self.finished.0 || self.rx.as_ref().is_some_and(|r| r.meta.id == id)
    }

    fn observe(
        &mut self,
        seq: NonZeroU32,
        snapshot: Snapshot,
        worker: &Progress,
        files: bool,
        send: &impl Fn(Packet),
        valid: impl Fn() -> bool,
    ) {
        self.local = Some(seq);
        if matches!(snapshot, Snapshot::Own) {
            worker.local.store(seq.get(), Ordering::Release);
            worker.suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.marker = None;
        let item = match snapshot {
            Snapshot::Copy(kind, data) => {
                let key = (kind, blake3::hash(&data), self.seen);
                if self.content == Some(key) {
                    worker.local.store(seq.get(), Ordering::Release);
                    worker.suppressed.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Some((key, data))
            }
            _ => None,
        };
        self.abort(send);
        self.content = None;
        self.revision += 1;
        worker.set(Status::Preparing);
        worker.local.store(seq.get(), Ordering::Release);
        if let Some((key, data)) = item {
            if let Some((meta, bytes)) =
                payload::pack(key.0, data, self.revision, self.seen).filter(|_| valid())
            {
                self.content = Some(key);
                self.tx = Some(Outgoing::new(meta, bytes, Instant::now()));
                worker.set(Status::Sending(0));
                return;
            }
        }
        worker.set(Status::Skipped);
        send(Packet::Hello {
            files,
            revision: self.revision,
        });
    }

    fn complete(&mut self, id: u64, accepted: bool, worker: &Progress) {
        if self.tx.as_ref().is_some_and(|tx| tx.meta.id == id) {
            self.tx = None;
            if accepted {
                worker.sent.fetch_add(1, Ordering::Relaxed);
                worker.set(Status::Complete);
            } else {
                self.content = None;
                worker.set(Status::Failed);
            }
        }
    }

    fn abort(&mut self, send: &impl Fn(Packet)) {
        if let Some(tx) = self.tx.take() {
            self.content = None;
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
        let expected = self.local;
        let accepted = payload::unpack(meta, input.bytes, files).is_some_and(|raw| {
            let valid = || live() && !worker.cancel.load(Ordering::Acquire);
            valid()
                && seq_num() == expected
                && self.apply_remote(meta, &raw, worker, || {
                    payload::publish(meta.kind, &raw, expected, valid)
                })
        });
        self.finished = (id, accepted);
        worker.set(if accepted {
            Status::Complete
        } else {
            Status::Failed
        });
        done(accepted);
    }

    fn apply_remote(
        &mut self,
        meta: Meta,
        raw: &[u8],
        worker: &Progress,
        publish: impl FnOnce() -> Option<(NonZeroU32, Option<Marker>)>,
    ) -> bool {
        let hash = blake3::hash(raw);
        let same = self
            .content
            .is_some_and(|(kind, digest, _)| kind == meta.kind && digest == hash);
        if same && meta.kind != Kind::Files {
            worker.suppressed.fetch_add(1, Ordering::Relaxed);
        } else {
            let Some((seq, marker)) = publish() else {
                return false;
            };
            self.local = Some(seq);
            self.marker = marker;
            worker.local.store(seq.get(), Ordering::Release);
            worker.received.fetch_add(1, Ordering::Relaxed);
        }
        self.content = Some((meta.kind, hash, meta.id));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_transfer_keeps_its_progress_and_rejects_new_copies() {
        let (meta, bytes) = payload::pack(Kind::Files, vec![37; 3000], 7, 0).unwrap();
        let mut rx = Incoming::new(meta, Instant::now());
        assert!(!rx.push(0, &bytes[..transfer::CHUNK], Instant::now()));
        let mut state = Exchange {
            rx: Some(rx),
            ..Default::default()
        };
        assert!(state.accepts_data(7, false));
        assert!(!state.accepts_data(8, false));
        assert!(state.accepts_data(8, true));
        let rx = state.rx.as_mut().unwrap();
        assert_eq!(rx.percent(), 33);
        for (index, chunk) in bytes.chunks(transfer::CHUNK).enumerate().skip(1) {
            rx.push(index, chunk, Instant::now());
        }
        assert_eq!(rx.percent(), 100);
        assert_eq!(rx.bytes, bytes);
        state.abort(&|_| {});
        assert!(state.rx.is_none());
        assert!(!state.accepts_data(8, false));
    }
    #[test]
    fn received_copy_survives_repeated_notifications_without_echo() {
        for kind in [Kind::Text, Kind::Dib, Kind::DibV5, Kind::Files] {
            let data = vec![37; 8192];
            let (meta, _) = payload::pack(kind, data.clone(), 7, 0).unwrap();
            let worker = Progress::default();
            let mut state = Exchange {
                seen: meta.id,
                ..Default::default()
            };
            assert!(state.apply_remote(meta, &data, &worker, || Some((
                NonZeroU32::new(1).unwrap(),
                None
            ))));
            for i in 2..=121 {
                let snapshot = if i <= 61 {
                    Snapshot::Own
                } else {
                    Snapshot::Copy(kind, data.clone())
                };
                state.observe(
                    NonZeroU32::new(i).unwrap(),
                    snapshot,
                    &worker,
                    true,
                    &|_| panic!("echo"),
                    || true,
                );
                assert!(state.tx.is_none());
                assert_eq!(state.revision, 0);
                assert_eq!(worker.local.load(Ordering::Acquire), i);
            }
            assert_eq!(worker.counts(), (0, 1, 120));
            let mut changed = data;
            changed[0] += 1;
            state.observe(
                NonZeroU32::new(122).unwrap(),
                Snapshot::Copy(kind, changed),
                &worker,
                true,
                &|_| unreachable!(),
                || true,
            );
            let tx = state.tx.as_ref().unwrap();
            assert_eq!((tx.meta.id, tx.meta.base), (1, 7));
        }
    }

    #[test]
    fn same_content_does_not_restart_transfer_or_rewrite_history() {
        let worker = Progress::default();
        let mut state = Exchange::default();
        let copy = |state: &mut Exchange, n| {
            state.observe(
                NonZeroU32::new(n).unwrap(),
                Snapshot::Copy(Kind::Text, b"copy".to_vec()),
                &worker,
                false,
                &|_| panic!("unexpected cancellation"),
                || true,
            );
        };
        copy(&mut state, 1);
        copy(&mut state, 2);
        state.complete(1, true, &worker);
        state.complete(1, true, &worker);
        copy(&mut state, 3);
        assert!(state.tx.is_none());
        assert_eq!(worker.counts(), (1, 0, 2));
        let (meta, data) = payload::pack(Kind::Text, b"copy".to_vec(), 1, 1).unwrap();
        state.seen = 1;
        assert!(state.apply_remote(meta, &data, &worker, || panic!("duplicate write")));
        assert_eq!(worker.counts(), (1, 0, 3));
        state.seen = 2;
        copy(&mut state, 4);
        assert_eq!(state.tx.as_ref().unwrap().meta.base, 2);
        state.complete(2, false, &worker);
        copy(&mut state, 5);
        assert_eq!(state.revision, 3);
        state.abort(&|p| assert!(matches!(p, Packet::Cancel { id: 3 })));
        copy(&mut state, 6);
        assert_eq!(state.tx.as_ref().unwrap().meta.id, 4);
    }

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
