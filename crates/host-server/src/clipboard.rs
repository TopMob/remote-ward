mod payload;
pub(crate) use payload::safe_name;
mod transfer;
use clipboard_win::{seq_num, Monitor};
use core_protocol::{
    ClipboardKind as Kind, ClipboardMeta as Meta, ClipboardPacket as Packet, ControlMessage,
};
use core_transport::secure::Control;
use payload::{Marker, ReadOutcome, StagedPayload};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use transfer::{Incoming, Outgoing};

const CTRL_QUEUE_CAP: usize = 64;
const DATA_QUEUE_CAP: usize = 128;
const MAX_ID_JUMP: u64 = 1_000_000;
const RETRY_BASE: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(2);
const MONITOR_RETRY: Duration = Duration::from_secs(5);
const LOG_INTERVAL: Duration = Duration::from_secs(10);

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
        let mut slot = self.status.lock();
        if *slot != value {
            *slot = value;
        }
    }
}

struct InboxState {
    ctrl: VecDeque<Packet>,
    data: VecDeque<Packet>,
    results: VecDeque<JobResult>,
    closed: bool,
    dropped_ctrl: u64,
    dropped_data: u64,
}

struct Inbox {
    state: parking_lot::Mutex<InboxState>,
    wake: parking_lot::Condvar,
}

impl Inbox {
    fn new() -> Self {
        Self {
            state: parking_lot::Mutex::new(InboxState {
                ctrl: VecDeque::with_capacity(16),
                data: VecDeque::with_capacity(32),
                results: VecDeque::with_capacity(4),
                closed: false,
                dropped_ctrl: 0,
                dropped_data: 0,
            }),
            wake: parking_lot::Condvar::new(),
        }
    }

    fn push_packet(&self, packet: Packet) -> (u64, u64) {
        let mut guard = self.state.lock();
        if guard.closed {
            return (0, 0);
        }
        let mut dropped = (0, 0);
        match packet {
            Packet::Data { .. } => {
                if guard.data.len() < DATA_QUEUE_CAP {
                    guard.data.push_back(packet);
                } else {
                    guard.dropped_data = guard.dropped_data.saturating_add(1);
                    dropped.1 = guard.dropped_data;
                }
            }
            _ => {
                if guard.ctrl.len() < CTRL_QUEUE_CAP {
                    guard.ctrl.push_back(packet);
                } else {
                    guard.dropped_ctrl = guard.dropped_ctrl.saturating_add(1);
                    dropped.0 = guard.dropped_ctrl;
                }
            }
        }
        self.wake.notify_one();
        dropped
    }

    fn push_result(&self, result: JobResult) {
        let mut guard = self.state.lock();
        if !guard.closed {
            guard.results.push_back(result);
            self.wake.notify_one();
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock();
        guard.closed = true;
        self.wake.notify_one();
    }

    fn drain(
        &self,
        timeout: Duration,
        ctrl_out: &mut Vec<Packet>,
        data_out: &mut Vec<Packet>,
        results_out: &mut Vec<JobResult>,
    ) -> bool {
        let mut guard = self.state.lock();
        if !guard.closed
            && guard.ctrl.is_empty()
            && guard.data.is_empty()
            && guard.results.is_empty()
        {
            self.wake.wait_for(&mut guard, timeout);
        }
        let closed = guard.closed;
        ctrl_out.extend(guard.ctrl.drain(..));
        for _ in 0..64 {
            let Some(packet) = guard.data.pop_front() else {
                break;
            };
            data_out.push(packet);
        }
        results_out.extend(guard.results.drain(..));
        !closed || !ctrl_out.is_empty() || !data_out.is_empty() || !results_out.is_empty()
    }
}

struct LogLimit {
    next: Option<Instant>,
    suppressed: u64,
}

impl LogLimit {
    const fn new() -> Self {
        Self {
            next: None,
            suppressed: 0,
        }
    }

    fn take(&mut self, now: Instant) -> Option<u64> {
        if self.next.is_some_and(|at| now < at) {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.next = Some(now + LOG_INTERVAL);
        let suppressed = self.suppressed;
        self.suppressed = 0;
        Some(suppressed)
    }
}

struct JobToken {
    id: u64,
    cancel: Arc<AtomicBool>,
}

enum Job {
    Prepare {
        token: JobToken,
        seq: NonZeroU32,
        files: bool,
        marker: Option<Marker>,
    },
    Apply {
        token: JobToken,
        meta: Meta,
        bytes: Vec<u8>,
        files: bool,
        expected: Option<NonZeroU32>,
        prev_content: Option<(Kind, blake3::Hash, u64)>,
    },
}

enum PreparedOutcome {
    Busy,
    Own,
    Stale,
    Unsupported,
    Ready {
        meta: Meta,
        bytes: Vec<u8>,
        hash: blake3::Hash,
    },
}

enum AppliedOutcome {
    Cancelled,
    Failed,
    Suppressed(blake3::Hash),
    Published {
        seq: NonZeroU32,
        marker: Option<Marker>,
        hash: blake3::Hash,
    },
}

struct JobResult {
    id: u64,
    outcome: JobOutcome,
}

enum JobOutcome {
    Prepared(PreparedOutcome),
    Applied(AppliedOutcome),
}

struct JobSlot {
    state: parking_lot::Mutex<(Option<Job>, bool)>,
    wake: parking_lot::Condvar,
}

impl JobSlot {
    fn new() -> Self {
        Self {
            state: parking_lot::Mutex::new((None, false)),
            wake: parking_lot::Condvar::new(),
        }
    }

    fn submit(&self, job: Job) {
        let mut guard = self.state.lock();
        guard.0 = Some(job);
        self.wake.notify_one();
    }

    fn take(&self) -> Option<Job> {
        let mut guard = self.state.lock();
        loop {
            if let Some(job) = guard.0.take() {
                return Some(job);
            }
            if guard.1 {
                return None;
            }
            self.wake.wait(&mut guard);
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock();
        guard.0 = None;
        guard.1 = true;
        self.wake.notify_one();
    }
}

struct ActiveJob {
    id: u64,
    cancel: Arc<AtomicBool>,
    kind: ActiveJobKind,
}

enum ActiveJobKind {
    Prepare {
        seq: NonZeroU32,
        prev_status: Status,
    },
    Apply {
        meta: Meta,
    },
}

impl ActiveJob {
    fn abort(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn run_job(job: Job) -> JobResult {
    match job {
        Job::Prepare {
            token,
            seq,
            files,
            marker,
        } => {
            let valid = || !token.cancel.load(Ordering::Acquire) && seq_num() == Some(seq);
            let outcome = match payload::snapshot_item(seq, files, marker) {
                None => PreparedOutcome::Stale,
                Some(ReadOutcome::Busy) => PreparedOutcome::Busy,
                Some(ReadOutcome::Own) => PreparedOutcome::Own,
                Some(ReadOutcome::Unsupported) => PreparedOutcome::Unsupported,
                Some(ReadOutcome::Files(paths)) => match payload::pack_files(paths, &valid) {
                    Some((meta, bytes, hash)) if valid() => {
                        PreparedOutcome::Ready { meta, bytes, hash }
                    }
                    _ if seq_num() != Some(seq) => PreparedOutcome::Stale,
                    _ => PreparedOutcome::Unsupported,
                },
                Some(ReadOutcome::Bytes(kind, data)) => {
                    if !valid() {
                        if seq_num() != Some(seq) {
                            PreparedOutcome::Stale
                        } else {
                            PreparedOutcome::Unsupported
                        }
                    } else {
                        let hash = blake3::hash(&data);
                        match payload::pack(kind, data, 1, 0) {
                            Some((meta, bytes)) if valid() => {
                                PreparedOutcome::Ready { meta, bytes, hash }
                            }
                            _ if seq_num() != Some(seq) => PreparedOutcome::Stale,
                            _ => PreparedOutcome::Unsupported,
                        }
                    }
                }
            };
            JobResult {
                id: token.id,
                outcome: JobOutcome::Prepared(outcome),
            }
        }
        Job::Apply {
            token,
            meta,
            bytes,
            files,
            expected,
            prev_content,
        } => {
            let valid = || !token.cancel.load(Ordering::Acquire);
            let outcome = if !valid() {
                AppliedOutcome::Cancelled
            } else if seq_num() != expected {
                AppliedOutcome::Failed
            } else if meta.kind == Kind::Files {
                match payload::unpack_and_stage(meta, bytes, files, &valid) {
                    Some((dir, paths, hash)) if valid() => {
                        match payload::publish_prepared(
                            StagedPayload::Files(dir, paths),
                            expected,
                            valid,
                        ) {
                            Some((seq, marker)) => AppliedOutcome::Published { seq, marker, hash },
                            None if !valid() => AppliedOutcome::Cancelled,
                            None => AppliedOutcome::Failed,
                        }
                    }
                    _ if !valid() => AppliedOutcome::Cancelled,
                    _ => AppliedOutcome::Failed,
                }
            } else {
                match payload::unpack(meta, bytes, files) {
                    Some(raw) if valid() => {
                        let hash = blake3::hash(&raw);
                        let same = prev_content
                            .is_some_and(|(kind, digest, _)| kind == meta.kind && digest == hash);
                        if same {
                            AppliedOutcome::Suppressed(hash)
                        } else {
                            match payload::publish_prepared(
                                StagedPayload::Bytes(meta.kind, raw),
                                expected,
                                valid,
                            ) {
                                Some((seq, marker)) => {
                                    AppliedOutcome::Published { seq, marker, hash }
                                }
                                None if !valid() => AppliedOutcome::Cancelled,
                                None => AppliedOutcome::Failed,
                            }
                        }
                    }
                    _ if !valid() => AppliedOutcome::Cancelled,
                    _ => AppliedOutcome::Failed,
                }
            };
            JobResult {
                id: token.id,
                outcome: JobOutcome::Applied(outcome),
            }
        }
    }
}

pub struct SharedExchange {
    inbox: Arc<Inbox>,
    drop_log: parking_lot::Mutex<LogLimit>,
    pub progress: Arc<Progress>,
}
impl Drop for SharedExchange {
    fn drop(&mut self) {
        self.progress.stop.store(true, Ordering::Release);
        self.inbox.close();
    }
}

pub fn transfer_kbps(available: u32, congested: bool) -> u32 {
    if available == 0 {
        return 0;
    }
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
        let inbox = Arc::new(Inbox::new());
        let progress = Arc::new(Progress::default());
        let worker_inbox = inbox.clone();
        let worker_progress = progress.clone();
        let jobs = Arc::new(JobSlot::new());
        let worker_jobs = jobs.clone();
        let result = std::thread::Builder::new()
            .name("clipboard-sync".into())
            .spawn(move || {
                let job_inbox = worker_inbox.clone();
                let job_slot = worker_jobs.clone();
                let io_worker = std::thread::Builder::new()
                    .name("clipboard-worker".into())
                    .spawn(move || {
                        while let Some(job) = job_slot.take() {
                            job_inbox.push_result(run_job(job));
                        }
                    });
                let worker_available = match io_worker {
                    Ok(_) => true,
                    Err(err) => {
                        tracing::warn!(error = %err, "Failed to start clipboard worker thread");
                        worker_progress.set(Status::Failed);
                        false
                    }
                };
                let live = || !worker_progress.stop.load(Ordering::Acquire) && active();
                let encode_log = std::cell::RefCell::new(LogLimit::new());
                let send = |packet| {
                    if !live() {
                        return;
                    }
                    match (ControlMessage::ClipboardSync { session_id, packet }).to_packet() {
                        Ok(bytes) => {
                            let _ = runtime.block_on(socket.send_session(session_id, &bytes, addr));
                        }
                        Err(err) => {
                            if let Some(suppressed) = encode_log.borrow_mut().take(Instant::now()) {
                                tracing::warn!(
                                    error = %err,
                                    suppressed,
                                    "Failed to serialize clipboard packet"
                                );
                            }
                        }
                    }
                };
                let mut monitor_log = LogLimit::new();
                let mut monitor = match Monitor::new() {
                    Ok(m) => Some(m),
                    Err(err) => {
                        tracing::warn!(error = %err, "Failed to open clipboard monitor");
                        None
                    }
                };
                let mut next_monitor_try = Instant::now() + MONITOR_RETRY;
                let mut state = Exchange::default();
                let mut announce = Instant::now();
                let mut scan = Instant::now();
                let mut retry_at: Option<Instant> = None;
                let mut retry_delay = RETRY_BASE;
                let mut retry_seq: Option<NonZeroU32> = None;
                let mut active_job: Option<ActiveJob> = None;
                let mut next_job_id = 1u64;
                let mut pending_apply: Option<(Meta, Vec<u8>, Option<NonZeroU32>)> = None;
                let mut ctrl_packets = Vec::with_capacity(16);
                let mut data_packets = Vec::with_capacity(64);
                let mut job_results = Vec::with_capacity(4);
                let mut last_status = Status::Waiting;
                let mut was_live = true;
                let set_status = |status: Status, last: &mut Status| {
                    if *last != status {
                        *last = status;
                        worker_progress.set(status);
                    }
                };

                while !worker_progress.stop.load(Ordering::Acquire) {
                    let busy_loop = state.tx.is_some() || active_job.is_some();
                    let wait = Duration::from_millis(if busy_loop { 4 } else { 30 });
                    ctrl_packets.clear();
                    data_packets.clear();
                    job_results.clear();
                    if !worker_inbox.drain(
                        wait,
                        &mut ctrl_packets,
                        &mut data_packets,
                        &mut job_results,
                    ) {
                        break;
                    }
                    let now = Instant::now();
                    if monitor.is_none() && now >= next_monitor_try {
                        match Monitor::new() {
                            Ok(m) => monitor = Some(m),
                            Err(err) => {
                                if let Some(suppressed) = monitor_log.take(now) {
                                    tracing::warn!(
                                        error = %err,
                                        suppressed,
                                        "Retrying clipboard monitor failed"
                                    );
                                }
                                next_monitor_try = now + MONITOR_RETRY;
                            }
                        }
                    }

                    for result in job_results.drain(..) {
                        if !active_job.as_ref().is_some_and(|j| j.id == result.id) {
                            continue;
                        }
                        let current = active_job.take().unwrap();
                        let cancelled = current_cancelled(&current.cancel, &worker_progress);
                        match (current.kind, result.outcome) {
                            (
                                ActiveJobKind::Prepare { seq, prev_status },
                                JobOutcome::Prepared(outcome),
                            ) => match outcome {
                                PreparedOutcome::Busy => {
                                    if retry_seq != Some(seq) {
                                        retry_delay = RETRY_BASE;
                                        retry_seq = Some(seq);
                                    } else {
                                        retry_delay = (retry_delay * 2).min(RETRY_MAX);
                                    }
                                    retry_at = Some(now + retry_delay);
                                    set_status(prev_status, &mut last_status);
                                }
                                PreparedOutcome::Stale => {
                                    retry_at = None;
                                    retry_seq = None;
                                    retry_delay = RETRY_BASE;
                                    set_status(prev_status, &mut last_status);
                                }
                                PreparedOutcome::Own => {
                                    retry_at = None;
                                    retry_seq = None;
                                    retry_delay = RETRY_BASE;
                                    state.local = Some(seq);
                                    worker_progress.local.store(seq.get(), Ordering::Release);
                                    worker_progress.suppressed.fetch_add(1, Ordering::Relaxed);
                                    set_status(prev_status, &mut last_status);
                                }
                                PreparedOutcome::Unsupported => {
                                    retry_at = None;
                                    retry_seq = None;
                                    retry_delay = RETRY_BASE;
                                    if !cancelled && seq_num() == Some(seq) && live() {
                                        state.local = Some(seq);
                                        state.marker = None;
                                        state.abort(&send);
                                        discard_pending_apply(
                                            &mut pending_apply,
                                            &mut state,
                                            &send,
                                        );
                                        state.content = None;
                                        state.revision = state.revision.saturating_add(1);
                                        worker_progress.local.store(seq.get(), Ordering::Release);
                                        set_status(Status::Skipped, &mut last_status);
                                        send(Packet::Hello {
                                            files,
                                            revision: state.revision,
                                        });
                                    } else {
                                        set_status(prev_status, &mut last_status);
                                    }
                                }
                                PreparedOutcome::Ready { meta, bytes, hash } => {
                                    retry_at = None;
                                    retry_seq = None;
                                    retry_delay = RETRY_BASE;
                                    if !cancelled && seq_num() == Some(seq) && live() && allow_new()
                                    {
                                        state.local = Some(seq);
                                        state.marker = None;
                                        let key = (meta.kind, hash, state.seen);
                                        if state.content == Some(key) {
                                            worker_progress
                                                .local
                                                .store(seq.get(), Ordering::Release);
                                            worker_progress
                                                .suppressed
                                                .fetch_add(1, Ordering::Relaxed);
                                            set_status(prev_status, &mut last_status);
                                        } else {
                                            state.abort(&send);
                                            discard_pending_apply(
                                                &mut pending_apply,
                                                &mut state,
                                                &send,
                                            );
                                            state.content = Some(key);
                                            state.revision = state.revision.saturating_add(1);
                                            let tx_meta = Meta {
                                                id: state.revision,
                                                base: state.seen,
                                                ..meta
                                            };
                                            worker_progress
                                                .local
                                                .store(seq.get(), Ordering::Release);
                                            state.tx = Some(Outgoing::new(tx_meta, bytes, now));
                                            set_status(Status::Sending(0), &mut last_status);
                                        }
                                    } else {
                                        set_status(prev_status, &mut last_status);
                                    }
                                }
                            },
                            (ActiveJobKind::Apply { meta }, JobOutcome::Applied(outcome)) => {
                                match outcome {
                                    AppliedOutcome::Published { seq, marker, hash } => {
                                        state.local = Some(seq);
                                        state.marker = marker;
                                        state.content = Some((meta.kind, hash, meta.id));
                                        worker_progress.local.store(seq.get(), Ordering::Release);
                                        worker_progress.received.fetch_add(1, Ordering::Relaxed);
                                        state.finished = (meta.id, true);
                                        set_status(Status::Complete, &mut last_status);
                                        send(Packet::Done {
                                            id: meta.id,
                                            accepted: true,
                                        });
                                    }
                                    AppliedOutcome::Suppressed(hash) => {
                                        state.content = Some((meta.kind, hash, meta.id));
                                        worker_progress.suppressed.fetch_add(1, Ordering::Relaxed);
                                        state.finished = (meta.id, true);
                                        set_status(Status::Complete, &mut last_status);
                                        send(Packet::Done {
                                            id: meta.id,
                                            accepted: true,
                                        });
                                    }
                                    AppliedOutcome::Cancelled => {
                                        state.finished = (meta.id, false);
                                        set_status(Status::Cancelled, &mut last_status);
                                        send(Packet::Done {
                                            id: meta.id,
                                            accepted: false,
                                        });
                                    }
                                    AppliedOutcome::Failed => {
                                        state.finished = (meta.id, false);
                                        set_status(Status::Failed, &mut last_status);
                                        send(Packet::Done {
                                            id: meta.id,
                                            accepted: false,
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    let is_live = live();
                    if !is_live
                        || state
                            .peer
                            .is_some_and(|at| now.duration_since(at) > Duration::from_secs(4))
                    {
                        if let Some(job) = &active_job {
                            job.abort();
                        }
                        discard_pending_apply(&mut pending_apply, &mut state, &send);
                        if state.peer.take().is_some() {
                            state.abort(&send);
                            worker_progress.files.store(false, Ordering::Release);
                            set_status(Status::Waiting, &mut last_status);
                        }
                        if !is_live {
                            if was_live {
                                budget(false);
                                was_live = false;
                            }
                            continue;
                        }
                    }
                    was_live = true;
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
                        .is_some_and(|m| m.try_recv().unwrap_or(true));
                    if worker_progress.cancel.swap(false, Ordering::AcqRel) {
                        if let Some(job) = &active_job {
                            job.abort();
                        }
                        discard_pending_apply(&mut pending_apply, &mut state, &send);
                        state.abort(&send);
                        set_status(Status::Cancelled, &mut last_status);
                    }
                    if let Some(ActiveJob {
                        cancel,
                        kind: ActiveJobKind::Prepare { .. },
                        ..
                    }) = &active_job
                    {
                        if !allow_new() {
                            cancel.store(true, Ordering::Release);
                        }
                    }
                    if worker_available
                        && state.peer.is_some()
                        && active_job.is_none()
                        && (changed || now >= scan || state.rx.is_some() || state.tx.is_some())
                    {
                        scan = now + Duration::from_millis(500);
                        if let Some(seq) = seq_num().filter(|n| Some(*n) != state.local) {
                            if retry_seq != Some(seq) {
                                retry_at = None;
                                retry_seq = None;
                                retry_delay = RETRY_BASE;
                            }
                            if !allow_new() {
                                state.local = Some(seq);
                                state.marker = None;
                                state.abort(&send);
                                discard_pending_apply(&mut pending_apply, &mut state, &send);
                                state.content = None;
                                state.revision = state.revision.saturating_add(1);
                                worker_progress.local.store(seq.get(), Ordering::Release);
                                set_status(Status::Skipped, &mut last_status);
                                send(Packet::Hello {
                                    files,
                                    revision: state.revision,
                                });
                            } else if retry_at.is_none_or(|at| now >= at) {
                                let cancel = Arc::new(AtomicBool::new(false));
                                let id = next_job_id;
                                next_job_id = next_job_id.saturating_add(1);
                                let prev_status = last_status;
                                set_status(Status::Preparing, &mut last_status);
                                active_job = Some(ActiveJob {
                                    id,
                                    cancel: cancel.clone(),
                                    kind: ActiveJobKind::Prepare { seq, prev_status },
                                });
                                worker_jobs.submit(Job::Prepare {
                                    token: JobToken { id, cancel },
                                    seq,
                                    files: worker_progress.files.load(Ordering::Acquire),
                                    marker: state.marker,
                                });
                            }
                        }
                    }
                    let mut ack = false;
                    let apply_in_flight = matches!(
                        active_job.as_ref().map(|j| &j.kind),
                        Some(ActiveJobKind::Apply { .. })
                    );
                    for packet in ctrl_packets.drain(..).chain(data_packets.drain(..)) {
                        if !live() {
                            break;
                        }
                        match packet {
                            Packet::Hello {
                                files: remote,
                                revision,
                            } => {
                                if state.peer.is_none() {
                                    if should_reset_on_hello(
                                        revision,
                                        &state,
                                        apply_in_flight,
                                        pending_apply.is_some(),
                                    ) {
                                        state.seen = 0;
                                        state.finished = (0, false);
                                        state.marker = None;
                                        state.content = None;
                                    }
                                    state.local = seq_num();
                                    worker_progress.local.store(
                                        state.local.map_or(0, NonZeroU32::get),
                                        Ordering::Release,
                                    );
                                    set_status(Status::Ready, &mut last_status);
                                    send(Packet::Hello {
                                        files,
                                        revision: state.revision,
                                    });
                                }
                                state.peer = Some(Instant::now());
                                worker_progress
                                    .files
                                    .store(files && remote, Ordering::Release);
                                if revision <= state.seen.saturating_add(MAX_ID_JUMP) {
                                    state.seen = state.seen.max(revision);
                                    if state.rx.as_ref().is_some_and(|r| r.meta.id < revision) {
                                        state.abort(&send);
                                        set_status(Status::Cancelled, &mut last_status);
                                    }
                                    if pending_apply
                                        .as_ref()
                                        .is_some_and(|(m, _, _)| m.id < revision)
                                    {
                                        discard_pending_apply(
                                            &mut pending_apply,
                                            &mut state,
                                            &send,
                                        );
                                        set_status(Status::Cancelled, &mut last_status);
                                    }
                                    if let Some(ActiveJob {
                                        cancel,
                                        kind: ActiveJobKind::Apply { meta },
                                        ..
                                    }) = &active_job
                                    {
                                        if meta.id < revision {
                                            cancel.store(true, Ordering::Release);
                                        }
                                    }
                                }
                            }
                            _ if state.peer.is_none() => {}
                            Packet::Data { meta, index, bytes } => {
                                let active_apply = match active_job.as_ref().map(|j| &j.kind) {
                                    Some(ActiveJobKind::Apply { meta }) => Some(*meta),
                                    _ => None,
                                };
                                match in_flight_apply_match(
                                    meta,
                                    pending_apply.as_ref().map(|(m, _, _)| *m),
                                    active_apply,
                                ) {
                                    InFlightMatch::Exact => {
                                        let chunks = (meta.size as usize).div_ceil(transfer::CHUNK);
                                        send(Packet::Ack {
                                            id: meta.id,
                                            next: chunks as u32,
                                            mask: 0,
                                        });
                                        continue;
                                    }
                                    InFlightMatch::Conflict => continue,
                                    InFlightMatch::None => {}
                                }
                                if !state.accepts_data(meta.id, allow_new()) {
                                    if payload::allowed(
                                        meta,
                                        worker_progress.files.load(Ordering::Acquire),
                                    ) && meta.id > state.seen
                                        && meta.id <= state.seen.saturating_add(MAX_ID_JUMP)
                                    {
                                        state.seen = meta.id;
                                        state.finished = (meta.id, false);
                                        if state.rx.take().is_some() {
                                            set_status(Status::Cancelled, &mut last_status);
                                        }
                                    }
                                    send(Packet::Done {
                                        id: meta.id,
                                        accepted: false,
                                    });
                                    continue;
                                }
                                if let Some(completed) = state.receive_chunk(
                                    meta,
                                    index,
                                    &bytes,
                                    &worker_progress,
                                    &send,
                                ) {
                                    ack = false;
                                    last_status = worker_progress.status();
                                    let expected = state.local;
                                    if worker_available
                                        && live()
                                        && !worker_progress.cancel.load(Ordering::Acquire)
                                        && seq_num() == expected
                                    {
                                        if let Some((old, _, _)) = pending_apply.replace((
                                            completed.0,
                                            completed.1,
                                            expected,
                                        )) {
                                            if old.id >= state.finished.0 {
                                                state.finished = (old.id, false);
                                            }
                                            send(Packet::Done {
                                                id: old.id,
                                                accepted: false,
                                            });
                                        }
                                    } else {
                                        state.finished = (completed.0.id, false);
                                        set_status(Status::Failed, &mut last_status);
                                        send(Packet::Done {
                                            id: completed.0.id,
                                            accepted: false,
                                        });
                                    }
                                } else {
                                    last_status = worker_progress.status();
                                    ack = true;
                                }
                            }
                            Packet::Ack { id, next, mask } => {
                                if let Some(tx) = state.tx.as_mut().filter(|tx| tx.meta.id == id) {
                                    tx.ack(next as usize, mask, Instant::now());
                                    set_status(Status::Sending(tx.percent()), &mut last_status);
                                }
                            }
                            Packet::Done { id, accepted } => {
                                state.complete(id, accepted, &worker_progress);
                                last_status = worker_progress.status();
                            }
                            Packet::Cancel { id } => {
                                let matches_rx = state.rx.as_ref().is_some_and(|r| r.meta.id == id);
                                let matches_apply = matches!(
                                    active_job.as_ref().map(|j| &j.kind),
                                    Some(ActiveJobKind::Apply { meta }) if meta.id == id
                                );
                                let matches_pending =
                                    pending_apply.as_ref().is_some_and(|(m, _, _)| m.id == id);
                                if matches_rx {
                                    state.rx = None;
                                    set_status(Status::Cancelled, &mut last_status);
                                }
                                if matches_apply {
                                    if let Some(job) = &active_job {
                                        job.abort();
                                    }
                                }
                                if matches_pending {
                                    pending_apply = None;
                                    set_status(Status::Cancelled, &mut last_status);
                                }
                                if id != 0
                                    && (matches_rx
                                        || matches_apply
                                        || matches_pending
                                        || id <= state.seen.saturating_add(MAX_ID_JUMP))
                                {
                                    if id > state.finished.0 {
                                        state.finished = (id, false);
                                    }
                                    state.seen = state.seen.max(id);
                                }
                            }
                        }
                    }
                    if active_job.is_none() {
                        if let Some((meta, bytes, expected)) = pending_apply.take() {
                            if live()
                                && !worker_progress.cancel.load(Ordering::Acquire)
                                && seq_num() == expected
                            {
                                let cancel = Arc::new(AtomicBool::new(false));
                                let id = next_job_id;
                                next_job_id = next_job_id.saturating_add(1);
                                set_status(Status::Receiving(100), &mut last_status);
                                active_job = Some(ActiveJob {
                                    id,
                                    cancel: cancel.clone(),
                                    kind: ActiveJobKind::Apply { meta },
                                });
                                worker_jobs.submit(Job::Apply {
                                    token: JobToken { id, cancel },
                                    meta,
                                    bytes,
                                    files: worker_progress.files.load(Ordering::Acquire),
                                    expected,
                                    prev_content: state.content,
                                });
                            } else {
                                state.finished = (meta.id, false);
                                set_status(Status::Failed, &mut last_status);
                                send(Packet::Done {
                                    id: meta.id,
                                    accepted: false,
                                });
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
                        set_status(Status::Failed, &mut last_status);
                    }
                    let (kbps, slow) = budget(state.tx.is_some());
                    if !worker_progress.cancel.load(Ordering::Acquire) {
                        if let Some(tx) = &mut state.tx {
                            tx.burst(Instant::now(), kbps, slow, &send);
                        }
                    }
                }
                if let Some(job) = &active_job {
                    job.abort();
                }
                worker_jobs.close();
                budget(false);
            });
        if let Err(err) = result {
            tracing::warn!(error = %err, "Failed to start clipboard sync thread");
            progress.set(Status::Failed);
            jobs.close();
        }
        Self {
            inbox,
            drop_log: parking_lot::Mutex::new(LogLimit::new()),
            progress,
        }
    }
    pub fn receive(&self, packet: Packet) {
        let (dropped_ctrl, dropped_data) = self.inbox.push_packet(packet);
        if dropped_ctrl > 0 || dropped_data > 0 {
            if let Some(suppressed) = self.drop_log.lock().take(Instant::now()) {
                tracing::warn!(
                    dropped_ctrl,
                    dropped_data,
                    suppressed,
                    "Clipboard receive queue full"
                );
            }
        }
    }
}

fn current_cancelled(job_cancel: &AtomicBool, progress: &Progress) -> bool {
    job_cancel.load(Ordering::Acquire) || progress.cancel.load(Ordering::Acquire)
}

#[derive(Debug, PartialEq, Eq)]
enum InFlightMatch {
    None,
    Exact,
    Conflict,
}

fn in_flight_apply_match(
    incoming: Meta,
    pending: Option<Meta>,
    active: Option<Meta>,
) -> InFlightMatch {
    for candidate in [pending, active].into_iter().flatten() {
        if candidate.id == incoming.id {
            return if candidate == incoming {
                InFlightMatch::Exact
            } else {
                InFlightMatch::Conflict
            };
        }
    }
    InFlightMatch::None
}

fn should_reset_on_hello(
    revision: u64,
    state: &Exchange,
    apply_in_flight: bool,
    has_pending_apply: bool,
) -> bool {
    revision == 0
        && state.seen > 0
        && state.tx.is_none()
        && state.rx.is_none()
        && !apply_in_flight
        && !has_pending_apply
}

fn discard_pending_apply(
    pending_apply: &mut Option<(Meta, Vec<u8>, Option<NonZeroU32>)>,
    state: &mut Exchange,
    send: &impl Fn(Packet),
) -> bool {
    let Some((meta, _, _)) = pending_apply.take() else {
        return false;
    };
    if meta.id >= state.finished.0 {
        state.finished = (meta.id, false);
    }
    send(Packet::Done {
        id: meta.id,
        accepted: false,
    });
    true
}

fn kind_rank(kind: Kind) -> u8 {
    match kind {
        Kind::Text => 0,
        Kind::Dib => 1,
        Kind::DibV5 => 2,
        Kind::Files => 3,
    }
}

fn tie_key(meta: Meta) -> (u64, u64, u32, u32, u32, u8) {
    (
        meta.id,
        meta.base,
        meta.crc,
        meta.raw,
        meta.size,
        kind_rank(meta.kind),
    )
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

    #[cfg(test)]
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
        self.revision = self.revision.saturating_add(1);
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

    fn receive_chunk(
        &mut self,
        meta: Meta,
        index: u32,
        bytes: &[u8],
        worker: &Progress,
        send: &impl Fn(Packet),
    ) -> Option<(Meta, Vec<u8>)> {
        let id = meta.id;
        let done = |accepted| send(Packet::Done { id, accepted });
        if id <= self.finished.0 || id < self.seen {
            done(self.finished == (id, true));
            return None;
        }
        let files = worker.files.load(Ordering::Acquire);
        if !payload::allowed(meta, files) || id > self.seen.saturating_add(MAX_ID_JUMP) {
            done(false);
            return None;
        }
        let total_chunks = (meta.size as usize).div_ceil(transfer::CHUNK);
        if index as usize >= total_chunks {
            done(false);
            return None;
        }
        let continuing_rx = self.rx.as_ref().is_some_and(|r| r.meta == meta);
        if !continuing_rx {
            if worker.cancel.load(Ordering::Acquire) {
                done(false);
                return None;
            }
            if let Some(tx) = &self.tx {
                let simultaneous = self.rx.is_none()
                    && self.revision > 0
                    && meta.base == self.revision - 1
                    && meta.id == tx.meta.base.saturating_add(1);
                if simultaneous && tie_key(meta) > tie_key(tx.meta) {
                    let tx_id = tx.meta.id;
                    self.tx = None;
                    self.content = None;
                    send(Packet::Cancel { id: tx_id });
                } else if simultaneous {
                    // Keep peer's outgoing slot alive until it observes our winning Data packet.
                    return None;
                } else {
                    done(false);
                    return None;
                }
            } else if meta.base != self.revision {
                done(false);
                return None;
            } else if self.local != seq_num() {
                if self.rx.take().is_some() {
                    worker.set(Status::Failed);
                }
                done(false);
                return None;
            }
            self.seen = id;
            if self.rx.as_ref().is_some_and(|r| r.meta.id != id) {
                self.rx = None;
            }
        }
        let rx = self
            .rx
            .get_or_insert_with(|| Incoming::new(meta, Instant::now()));
        if meta != rx.meta {
            return None;
        }
        if !rx.push(index as usize, bytes, Instant::now()) {
            worker.set(Status::Receiving(rx.percent()));
            return None;
        }
        worker.set(Status::Receiving(100));
        send(rx.ack());
        let input = self.rx.take().unwrap();
        Some((meta, input.bytes))
    }

    #[cfg(test)]
    fn receive(
        &mut self,
        meta: Meta,
        index: u32,
        bytes: &[u8],
        worker: &Progress,
        live: &impl Fn() -> bool,
        send: &impl Fn(Packet),
    ) {
        let Some((meta, data)) = self.receive_chunk(meta, index, bytes, worker, send) else {
            return;
        };
        let files = worker.files.load(Ordering::Acquire);
        let expected = self.local;
        let accepted = live()
            && !worker.cancel.load(Ordering::Acquire)
            && seq_num() == expected
            && payload::unpack(meta, data, files).is_some_and(|raw| {
                let valid = || live() && !worker.cancel.load(Ordering::Acquire);
                valid() && seq_num() == expected && self.apply_remote(meta, &raw, worker, || None)
            });
        self.finished = (meta.id, accepted);
        worker.set(if accepted {
            Status::Complete
        } else {
            Status::Failed
        });
        send(Packet::Done {
            id: meta.id,
            accepted,
        });
    }

    #[cfg(test)]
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
use payload::Snapshot;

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
        assert_eq!(state.seen, 0);
        assert_eq!(state.finished, (5, true));
        state.abort(&|p| assert!(matches!(p, Packet::Cancel { id: 3 })));
        assert!(state.tx.is_none());
    }

    #[test]
    fn simultaneous_copy_elects_one_winner_symmetrically() {
        let local = seq_num();
        let worker_a = Progress::default();
        let worker_b = Progress::default();
        let mut a = Exchange {
            local,
            ..Default::default()
        };
        let mut b = Exchange {
            local,
            ..Default::default()
        };
        a.observe(
            NonZeroU32::new(1).unwrap(),
            Snapshot::Copy(Kind::Text, b"alpha".to_vec()),
            &worker_a,
            false,
            &|_| panic!("unexpected cancel"),
            || true,
        );
        b.observe(
            NonZeroU32::new(1).unwrap(),
            Snapshot::Copy(Kind::Text, b"beta".to_vec()),
            &worker_b,
            false,
            &|_| panic!("unexpected cancel"),
            || true,
        );
        let a_meta = a.tx.as_ref().unwrap().meta;
        let b_meta = b.tx.as_ref().unwrap().meta;
        assert_ne!(tie_key(a_meta), tie_key(b_meta));
        let a_packets = std::cell::RefCell::new(Vec::new());
        let b_packets = std::cell::RefCell::new(Vec::new());
        a.tx.as_mut()
            .unwrap()
            .burst(Instant::now(), 8000, false, &|p| {
                a_packets.borrow_mut().push(p)
            });
        b.tx.as_mut()
            .unwrap()
            .burst(Instant::now(), 8000, false, &|p| {
                b_packets.borrow_mut().push(p)
            });
        let Packet::Data {
            meta: am,
            index: ai,
            bytes: ab,
        } = a_packets.into_inner().pop().unwrap()
        else {
            panic!()
        };
        let Packet::Data {
            meta: bm,
            index: bi,
            bytes: bb,
        } = b_packets.into_inner().pop().unwrap()
        else {
            panic!()
        };
        a.local = seq_num();
        b.local = seq_num();
        let a_sent = std::cell::RefCell::new(Vec::new());
        let b_sent = std::cell::RefCell::new(Vec::new());
        let a_done = a.receive_chunk(bm, bi, &bb, &worker_a, &|p| a_sent.borrow_mut().push(p));
        let b_done = b.receive_chunk(am, ai, &ab, &worker_b, &|p| b_sent.borrow_mut().push(p));
        if tie_key(a_meta) > tie_key(b_meta) {
            assert!(a.tx.is_some());
            assert!(a_done.is_none());
            assert!(a_sent.borrow().is_empty());
            assert!(b.tx.is_none());
            assert!(b_done.is_some());
            assert!(matches!(
                b_sent.borrow().first(),
                Some(Packet::Cancel { id: 1 })
            ));
        } else {
            assert!(b.tx.is_some());
            assert!(b_done.is_none());
            assert!(b_sent.borrow().is_empty());
            assert!(a.tx.is_none());
            assert!(a_done.is_some());
            assert!(matches!(
                a_sent.borrow().first(),
                Some(Packet::Cancel { id: 1 })
            ));
        }
    }

    #[test]
    fn malformed_metadata_does_not_poison_sequence_state() {
        let mut state = Exchange::default();
        let worker = Progress::default();
        let bad = Meta {
            id: u64::MAX,
            base: 0,
            kind: Kind::Text,
            raw: 10,
            size: 0,
            crc: 0,
        };
        assert!(state
            .receive_chunk(bad, 0, b"", &worker, &|p| assert!(matches!(
                p,
                Packet::Done {
                    accepted: false,
                    ..
                }
            )))
            .is_none());
        assert_eq!(state.seen, 0);
        assert_eq!(state.finished, (0, false));
        let bad_index = Meta {
            id: 1,
            base: 0,
            kind: Kind::Text,
            raw: 4,
            size: 4,
            crc: crc32fast::hash(b"test"),
        };
        assert!(state
            .receive_chunk(bad_index, 9, b"test", &worker, &|_| {})
            .is_none());
        assert_eq!(state.seen, 0);
        assert_eq!(state.finished, (0, false));
    }

    #[test]
    fn inbox_separates_control_from_data_and_zero_budget_pauses() {
        let inbox = Inbox::new();
        for i in 0..DATA_QUEUE_CAP {
            let (dc, dd) = inbox.push_packet(Packet::Data {
                meta: Meta {
                    id: 1,
                    base: 0,
                    kind: Kind::Text,
                    raw: 1,
                    size: 1,
                    crc: 0,
                },
                index: i as u32,
                bytes: vec![1],
            });
            assert_eq!((dc, dd), (0, 0));
        }
        assert_eq!(
            inbox
                .push_packet(Packet::Data {
                    meta: Meta {
                        id: 1,
                        base: 0,
                        kind: Kind::Text,
                        raw: 1,
                        size: 1,
                        crc: 0,
                    },
                    index: 200,
                    bytes: vec![1],
                })
                .1,
            1
        );
        assert_eq!(inbox.push_packet(Packet::Cancel { id: 1 }), (0, 0));
        let (mut ctrl, mut data, mut results) = (Vec::new(), Vec::new(), Vec::new());
        assert!(inbox.drain(Duration::from_millis(1), &mut ctrl, &mut data, &mut results));
        assert_eq!(ctrl.len(), 1);
        assert!(matches!(ctrl[0], Packet::Cancel { id: 1 }));
        assert_eq!(data.len(), 64);
        assert_eq!(transfer_kbps(0, false), 0);
        assert_eq!(transfer_kbps(0, true), 0);
        assert_eq!(transfer_kbps(500, true), 16);
    }

    #[test]
    fn pending_apply_guards_reset_meta_match_and_discard() {
        let meta = Meta {
            id: 5,
            base: 2,
            kind: Kind::Text,
            raw: 100,
            size: 100,
            crc: 42,
        };
        let state = Exchange {
            seen: 5,
            ..Default::default()
        };
        assert!(!should_reset_on_hello(0, &state, false, true));
        assert!(!should_reset_on_hello(0, &state, true, false));
        assert!(should_reset_on_hello(0, &state, false, false));

        assert_eq!(
            in_flight_apply_match(meta, Some(meta), None),
            InFlightMatch::Exact
        );
        assert_eq!(
            in_flight_apply_match(Meta { size: 9999, ..meta }, Some(meta), None),
            InFlightMatch::Conflict
        );
        assert_eq!(
            in_flight_apply_match(Meta { id: 6, ..meta }, Some(meta), None),
            InFlightMatch::None
        );

        let mut pending = Some((meta, vec![1, 2, 3], None));
        let mut state = Exchange {
            finished: (3, true),
            ..Default::default()
        };
        let sent = std::cell::RefCell::new(Vec::new());
        assert!(discard_pending_apply(&mut pending, &mut state, &|p| {
            sent.borrow_mut().push(p)
        }));
        assert!(pending.is_none());
        assert_eq!(state.finished, (5, false));
        assert!(matches!(
            sent.borrow().as_slice(),
            [Packet::Done {
                id: 5,
                accepted: false
            }]
        ));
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
