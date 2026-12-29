mod engine;
mod storage;
#[cfg(test)]
mod tests;
mod window;
use core_protocol::{
    transfer::{negotiate, Offer, Packet, FILES},
    ControlMessage,
};
use core_transport::secure::Control;
use parking_lot::Mutex;
use std::{
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Connecting,
    Disabled,
    Ready,
    Scanning,
    Offering,
    Waiting,
    Sending,
    Receiving,
    Complete,
    Refused,
    Cancelled,
    Timeout,
    Collision,
    NoSpace,
    Failed,
    Disconnected,
}

impl Phase {
    pub fn available(self) -> bool {
        matches!(
            self,
            Self::Ready
                | Self::Complete
                | Self::Refused
                | Self::Cancelled
                | Self::Timeout
                | Self::Collision
                | Self::NoSpace
                | Self::Failed
        )
    }
}

#[derive(Default, Clone)]
pub struct View {
    pub phase: Phase,
    pub id: u64,
    pub name: String,
    pub directory: bool,
    pub entries: u32,
    pub total: u64,
    pub done: u64,
    pub speed: u64,
    pub stalled: bool,
}

enum Command {
    Send(PathBuf),
    Accept(u64, PathBuf),
}

#[derive(Clone)]
pub struct Handle {
    pub session_id: u64,
    view: Arc<Mutex<View>>,
    commands: mpsc::SyncSender<Command>,
    cancel: Arc<AtomicU64>,
    pub dialog: Arc<AtomicBool>,
}

impl Handle {
    pub fn view(&self) -> View {
        self.view.lock().clone()
    }
    pub fn send(&self, path: PathBuf) {
        if self.view.lock().phase.available() {
            let _ = self.commands.try_send(Command::Send(path));
        }
    }
    pub fn accept(&self, id: u64, path: PathBuf) {
        let _ = self.commands.try_send(Command::Accept(id, path));
    }
    pub fn cancel(&self, id: u64) {
        self.cancel.store(id, Ordering::Release);
    }
}

pub struct Endpoint {
    pub handle: Handle,
    inbox: mpsc::SyncSender<(u64, Packet)>,
    negotiated: Arc<Mutex<Option<bool>>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct Budget {
    since: Instant,
    total: u64,
    sent: u64,
    rate: u32,
    credit: u64,
    at: Instant,
}

const COST: u64 = 1280 * 8;

impl Budget {
    fn allowance(&mut self, now: Instant, total: u64, limit: u32, busy: bool) -> usize {
        let dt = now.duration_since(self.since);
        if dt >= Duration::from_millis(250) {
            let other = total.wrapping_sub(self.total).saturating_sub(self.sent);
            let used = (other as f64 * 8. / dt.as_secs_f64() / 1000.) as u32;
            self.rate = limit.saturating_sub(used.saturating_add(128)) / 2;
            self.sent = 0;
            self.since = now;
            self.total = total;
        }
        let elapsed = now.duration_since(self.at).as_micros().min(100_000) as u64;
        self.at = now;
        self.credit = if busy || self.rate == 0 {
            0
        } else {
            (self.credit + elapsed * u64::from(self.rate.min(limit)) / 1000).min(4 * COST)
        };
        (self.credit / COST) as usize
    }
}

impl Endpoint {
    pub fn negotiate(&self, bits: u32) {
        self.negotiated
            .lock()
            .get_or_insert(negotiate(true, bits) == FILES);
    }
    pub fn receive(&self, session_id: u64, id: u64, packet: Packet) {
        if self.handle.session_id == session_id && *self.negotiated.lock() == Some(true) {
            let _ = self.inbox.try_send((id, packet));
        }
    }

    pub fn start(
        socket: Arc<Control>,
        addr: SocketAddr,
        session_id: u64,
        host: bool,
        active: impl Fn() -> bool + Send + 'static,
        limit: impl Fn() -> (u32, bool) + Send + 'static,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Handle::current();
        let (inbox, rx) = mpsc::sync_channel(128);
        let (commands, cmd) = mpsc::sync_channel(1);
        let ui = Handle {
            session_id,
            view: Default::default(),
            commands,
            cancel: Default::default(),
            dialog: Default::default(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let negotiated = Arc::new(Mutex::new(host.then_some(true)));
        let endpoint = Self {
            handle: ui.clone(),
            inbox,
            negotiated: negotiated.clone(),
            stop: stop.clone(),
        };
        std::thread::Builder::new()
            .name("file-transfer".into())
            .spawn(move || {
                let live = || !stop.load(Ordering::Acquire) && active();
                let wire = |msg: ControlMessage| {
                    if live() {
                        if let Ok(bytes) = msg.to_packet() {
                            return runtime
                                .block_on(socket.send_session(session_id, &bytes, addr))
                                .map_or(0, |len| len as u64 + 72);
                        }
                    }
                    0
                };
                let now = Instant::now();
                let mut announce = now;
                let mut state = engine::Engine::new(host, now);
                let mut budget = Budget {
                    since: now,
                    total: socket.outbound_bytes(),
                    sent: 0,
                    rate: 0,
                    credit: 0,
                    at: now,
                };
                while live() {
                    let now = Instant::now();
                    if state.view.phase == Phase::Connecting {
                        let agreement = *negotiated.lock();
                        match agreement {
                            Some(true) => state.view.phase = Phase::Ready,
                            Some(false) => state.view.phase = Phase::Disabled,
                            None if now >= announce => {
                                wire(ControlMessage::Capabilities {
                                    session_id,
                                    bits: FILES,
                                    reply: false,
                                });
                                announce = now + Duration::from_secs(1);
                            }
                            _ => {}
                        }
                    }
                    let sent = std::cell::Cell::new(0);
                    let send = |id, packet| {
                        let n = wire(ControlMessage::Transfer {
                            session_id,
                            id,
                            packet,
                        });
                        sent.set(sent.get() + n);
                    };
                    let abort = ui.cancel.swap(0, Ordering::AcqRel);
                    if abort != 0 && abort == state.view.id && !state.view.phase.available() {
                        let phase = if state.view.phase == Phase::Waiting {
                            Phase::Refused
                        } else {
                            Phase::Cancelled
                        };
                        state.stop(phase, &send);
                    }
                    let result = (|| -> io::Result<()> {
                        if let Ok(command) = cmd.try_recv() {
                            if matches!(command, Command::Send(_)) && state.view.phase.available() {
                                *ui.view.lock() = View {
                                    phase: Phase::Scanning,
                                    id: state.pending_id(),
                                    ..Default::default()
                                };
                            }
                            state.command(
                                command,
                                now,
                                &|| live() && ui.cancel.load(Ordering::Acquire) == 0,
                                &send,
                            )?;
                        }
                        let wait = if state.view.phase == Phase::Sending {
                            2
                        } else {
                            30
                        };
                        let first = rx.recv_timeout(Duration::from_millis(wait)).ok();
                        let mut ack = None;
                        for (id, packet) in first.into_iter().chain(rx.try_iter()).take(16) {
                            if !live() {
                                return Ok(());
                            }
                            let reply = std::cell::RefCell::new(None);
                            state.packet(
                                id,
                                packet,
                                Instant::now(),
                                &|| live() && ui.cancel.load(Ordering::Acquire) != id,
                                &|id, p| {
                                    if matches!(p, Packet::Ack { .. }) {
                                        *reply.borrow_mut() = Some((id, p));
                                    } else {
                                        send(id, p);
                                    }
                                },
                            )?;
                            if let Some(value) = reply.into_inner() {
                                ack = Some(value);
                            }
                        }
                        if let Some((id, p)) = ack {
                            send(id, p);
                        }
                        let now = Instant::now();
                        let (kbps, busy) = limit();
                        let count = budget.allowance(
                            now,
                            socket.outbound_bytes(),
                            kbps,
                            busy || socket.outbound_delay() >= Duration::from_millis(8),
                        );
                        let used = state.tick(now, count, &send)?;
                        state.view.stalled = state.view.phase == Phase::Sending
                            && (budget.rate == 0
                                || busy
                                || socket.outbound_delay() >= Duration::from_millis(8));
                        budget.credit -= used as u64 * COST;
                        Ok(())
                    })();
                    if let Err(e) = result {
                        let phase = match e.kind() {
                            io::ErrorKind::AlreadyExists => Phase::Collision,
                            io::ErrorKind::StorageFull => Phase::NoSpace,
                            _ if ui.cancel.load(Ordering::Acquire) == state.view.id => {
                                Phase::Cancelled
                            }
                            _ => Phase::Failed,
                        };
                        state.stop(phase, &send);
                    }
                    budget.sent += sent.get();
                    *ui.view.lock() = state.view.clone();
                }
                drop(state);
                *ui.view.lock() = View {
                    phase: Phase::Disconnected,
                    ..Default::default()
                };
            })?;
        Ok(endpoint)
    }
}
