use super::*;
use core_protocol::InputEvent;
use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;

const MAX_PENDING_INPUT_EVENTS: usize = 128;
const MOUSE_MOVE_SOFT_LIMIT: usize = 64;
const WHEEL_WINDOW_BITS: u32 = 64;

#[derive(Default)]
pub(super) struct InputTracker {
    session_id: u64,
    latest_seq: Option<u32>,
    wheel_seen: u64,
}

impl InputTracker {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn accept(&mut self, session_id: u64, packet: &InputPacket) -> bool {
        if session_id == 0 || packet.session_id != session_id {
            return false;
        }
        if self.session_id != session_id {
            self.session_id = session_id;
            self.latest_seq = Some(packet.sequence);
            self.wheel_seen = 0;
            return true;
        }
        let Some(latest) = self.latest_seq else {
            self.latest_seq = Some(packet.sequence);
            self.wheel_seen = 0;
            return true;
        };
        if core_transport::is_newer_frame(packet.sequence, latest) {
            let shift = packet.sequence.wrapping_sub(latest);
            if matches!(packet.event, InputEvent::MouseWheel { .. }) {
                self.wheel_seen = if shift >= WHEEL_WINDOW_BITS {
                    1
                } else {
                    (self.wheel_seen << shift) | 1
                };
            } else {
                self.wheel_seen = if shift >= WHEEL_WINDOW_BITS {
                    0
                } else {
                    self.wheel_seen << shift
                };
            }
            self.latest_seq = Some(packet.sequence);
            return true;
        }
        if !matches!(packet.event, InputEvent::MouseWheel { .. }) {
            return false;
        }
        let back = latest.wrapping_sub(packet.sequence);
        if back >= WHEEL_WINDOW_BITS {
            return false;
        }
        let bit = 1u64 << back;
        if (self.wheel_seen & bit) != 0 {
            return false;
        }
        self.wheel_seen |= bit;
        true
    }
}

enum QueuedItem {
    Event {
        session_id: u64,
        event: InputEvent,
    },
    Release,
    Region {
        session_id: u64,
        region: (i32, i32, u32, u32),
    },
    Refresh,
}

#[derive(Default)]
struct QueueState {
    items: VecDeque<QueuedItem>,
    event_count: usize,
    closed: bool,
}

pub(super) struct InputQueue {
    state: std::sync::Mutex<QueueState>,
    wake: std::sync::Condvar,
}

#[derive(Clone)]
pub(super) struct InputSender {
    queue: Arc<InputQueue>,
}

pub(super) struct InputWorker {
    queue: Arc<InputQueue>,
    thread: Option<JoinHandle<()>>,
}

impl InputSender {
    pub(super) fn enqueue_event(&self, session_id: u64, event: InputEvent) -> bool {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || session_id == 0 {
            return false;
        }
        let is_move = matches!(
            event,
            InputEvent::MouseMoveRelative { .. } | InputEvent::MouseMoveAbsolute { .. }
        );
        if let Some(QueuedItem::Event {
            session_id: prev_sid,
            event: prev,
        }) = guard.items.back_mut()
        {
            if *prev_sid == session_id {
                match (prev, &event) {
                    (
                        InputEvent::MouseMoveRelative { dx, dy },
                        InputEvent::MouseMoveRelative { dx: ndx, dy: ndy },
                    ) => {
                        *dx = dx.saturating_add(*ndx);
                        *dy = dy.saturating_add(*ndy);
                        drop(guard);
                        self.queue.wake.notify_one();
                        return true;
                    }
                    (
                        InputEvent::MouseMoveAbsolute { x, y },
                        InputEvent::MouseMoveAbsolute { x: nx, y: ny },
                    ) => {
                        *x = *nx;
                        *y = *ny;
                        drop(guard);
                        self.queue.wake.notify_one();
                        return true;
                    }
                    _ => {}
                }
            }
        }
        if is_move && guard.event_count >= MOUSE_MOVE_SOFT_LIMIT {
            return false;
        }
        if guard.event_count >= MAX_PENDING_INPUT_EVENTS {
            return false;
        }
        guard
            .items
            .push_back(QueuedItem::Event { session_id, event });
        guard.event_count += 1;
        drop(guard);
        self.queue.wake.notify_one();
        true
    }

    pub(super) fn enqueue_release(&self) {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        guard
            .items
            .retain(|item| !matches!(item, QueuedItem::Event { .. }));
        guard.event_count = 0;
        if !matches!(guard.items.back(), Some(QueuedItem::Release)) {
            guard.items.push_back(QueuedItem::Release);
        }
        drop(guard);
        self.queue.wake.notify_one();
    }

    pub(super) fn enqueue_region(&self, session_id: u64, region: (i32, i32, u32, u32)) {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || session_id == 0 {
            return;
        }
        if let Some(QueuedItem::Region {
            session_id: prev_sid,
            region: prev_region,
        }) = guard.items.back_mut()
        {
            *prev_sid = session_id;
            *prev_region = region;
        } else {
            guard
                .items
                .push_back(QueuedItem::Region { session_id, region });
        }
        drop(guard);
        self.queue.wake.notify_one();
    }

    pub(super) fn enqueue_refresh(&self) {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        if matches!(
            guard.items.back(),
            Some(QueuedItem::Refresh | QueuedItem::Region { .. })
        ) {
            return;
        }
        guard.items.push_back(QueuedItem::Refresh);
        drop(guard);
        self.queue.wake.notify_one();
    }
}

impl InputWorker {
    pub(super) fn spawn(
        state: Arc<ServerState>,
        injector: Arc<WindowsInputInjector>,
    ) -> (InputSender, Self) {
        let queue = Arc::new(InputQueue {
            state: std::sync::Mutex::new(QueueState::default()),
            wake: std::sync::Condvar::new(),
        });
        let worker_queue = Arc::clone(&queue);
        let thread = std::thread::Builder::new()
            .name("host-input".into())
            .spawn(move || {
                let mut batch = Vec::with_capacity(MAX_PENDING_INPUT_EVENTS);
                run_worker_loop(
                    &worker_queue,
                    &mut batch,
                    || state.is_running.load(Ordering::Acquire),
                    || state.session_id.load(Ordering::Acquire),
                    || state.capture_primed.load(Ordering::Acquire),
                    |events| {
                        if let Err(err) = injector.inject_batch(events) {
                            tracing::trace!("Ошибка инжекции пакета ввода: {:?}", err);
                        }
                    },
                    || injector.release_all(),
                    |(x, y, w, h)| {
                        injector.update_region(x, y, w, h);
                        if let Err(err) = injector.refresh_virtual_screen() {
                            tracing::trace!("Не удалось обновить границы экрана: {:?}", err);
                        }
                    },
                    || {
                        if let Err(err) = injector.refresh_virtual_screen() {
                            tracing::trace!("Не удалось обновить границы экрана: {:?}", err);
                        }
                    },
                );
            })
            .ok();
        if thread.is_none() {
            tracing::warn!("Не удалось запустить поток ввода host-input");
        }
        (
            InputSender {
                queue: Arc::clone(&queue),
            },
            Self { queue, thread },
        )
    }

    pub(super) async fn shutdown(mut self) {
        {
            let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
        }
        self.queue.wake.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        drop(guard);
        self.queue.wake.notify_all();
    }
}

enum WorkItem {
    Events {
        session_id: u64,
    },
    Release,
    Region {
        session_id: u64,
        region: (i32, i32, u32, u32),
    },
    Refresh,
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    queue: &InputQueue,
    batch: &mut Vec<InputEvent>,
    is_running: impl Fn() -> bool,
    active_session: impl Fn() -> u64,
    is_primed: impl Fn() -> bool,
    mut dispatch: impl FnMut(&[InputEvent]),
    mut release: impl FnMut(),
    mut apply_region: impl FnMut((i32, i32, u32, u32)),
    mut refresh: impl FnMut(),
) {
    loop {
        batch.clear();
        let next = {
            let mut guard = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            while guard.items.is_empty() && !guard.closed {
                guard = queue.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if guard.closed {
                match guard.items.pop_front() {
                    Some(QueuedItem::Release) => WorkItem::Release,
                    Some(QueuedItem::Event { .. }) => {
                        guard.event_count = guard.event_count.saturating_sub(1);
                        continue;
                    }
                    Some(_) => continue,
                    None => break,
                }
            } else {
                match guard.items.pop_front() {
                    Some(QueuedItem::Release) => WorkItem::Release,
                    Some(QueuedItem::Region { session_id, region }) => {
                        WorkItem::Region { session_id, region }
                    }
                    Some(QueuedItem::Refresh) => WorkItem::Refresh,
                    Some(QueuedItem::Event { session_id, event }) => {
                        guard.event_count = guard.event_count.saturating_sub(1);
                        batch.push(event);
                        while let Some(QueuedItem::Event {
                            session_id: next_sid,
                            ..
                        }) = guard.items.front()
                        {
                            if *next_sid != session_id {
                                break;
                            }
                            if let Some(QueuedItem::Event { event, .. }) = guard.items.pop_front() {
                                guard.event_count = guard.event_count.saturating_sub(1);
                                batch.push(event);
                            }
                        }
                        WorkItem::Events { session_id }
                    }
                    None => continue,
                }
            }
        };

        match next {
            WorkItem::Release => release(),
            WorkItem::Region { session_id, region } => {
                if !is_running() {
                    continue;
                }
                let current = active_session();
                if current == 0 || current == session_id {
                    apply_region(region);
                }
            }
            WorkItem::Refresh => {
                if is_running() {
                    refresh();
                }
            }
            WorkItem::Events { session_id } => {
                if !is_running() || active_session() != session_id || !is_primed() {
                    continue;
                }
                dispatch(batch);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_queue() -> (InputSender, Arc<InputQueue>) {
        let queue = Arc::new(InputQueue {
            state: std::sync::Mutex::new(QueueState::default()),
            wake: std::sync::Condvar::new(),
        });
        (
            InputSender {
                queue: Arc::clone(&queue),
            },
            queue,
        )
    }

    struct DrainResult {
        batches: Vec<Vec<InputEvent>>,
        releases: usize,
        regions: Vec<(i32, i32, u32, u32)>,
        refreshes: usize,
    }

    fn drain_once(
        queue: &Arc<InputQueue>,
        running: bool,
        active_sid: u64,
        primed: bool,
    ) -> DrainResult {
        {
            let mut guard = queue.state.lock().unwrap();
            guard.closed = false;
        }
        let mut batches = Vec::new();
        let mut releases = 0;
        let mut regions = Vec::new();
        let mut refreshes = 0;
        let mut batch = Vec::new();
        let q = Arc::clone(queue);
        let worker = std::thread::spawn(move || {
            run_worker_loop(
                &q,
                &mut batch,
                || running,
                || active_sid,
                || primed,
                |events| batches.push(events.to_vec()),
                || releases += 1,
                |region| regions.push(region),
                || refreshes += 1,
            );
            DrainResult {
                batches,
                releases,
                regions,
                refreshes,
            }
        });
        while !queue.state.lock().unwrap().items.is_empty() {
            std::thread::yield_now();
        }
        queue.state.lock().unwrap().closed = true;
        queue.wake.notify_all();
        worker.join().unwrap()
    }

    #[test]
    fn mouse_wheel_reorders_within_window_without_duplicating_or_accepting_old_keys() {
        let mut tracker = InputTracker::default();
        let wheel = |sid, seq| {
            InputPacket::new(
                sid,
                seq,
                InputEvent::MouseWheel {
                    delta_y: 120,
                    delta_x: 0,
                },
            )
        };
        let key_up = |sid, seq| InputPacket::new(sid, seq, InputEvent::keyboard(29, false, false));
        let rel =
            |sid, seq| InputPacket::new(sid, seq, InputEvent::MouseMoveRelative { dx: 1, dy: 0 });

        assert!(tracker.accept(1, &rel(1, 10)));
        assert!(tracker.accept(1, &rel(1, 14)));
        assert!(tracker.accept(1, &wheel(1, 12)));
        assert!(!tracker.accept(1, &wheel(1, 12)));
        assert!(!tracker.accept(1, &key_up(1, 13)));
        assert!(tracker.accept(1, &wheel(1, 15)));
        assert!(tracker.accept(1, &wheel(1, 11)));
        assert!(!tracker.accept(1, &wheel(1, 15)));
        assert!(tracker.accept(1, &rel(1, 90)));
        assert!(!tracker.accept(1, &wheel(1, 20)));
        assert!(tracker.accept(2, &wheel(2, 1)));
    }

    #[test]
    fn queue_coalesces_moves_batches_events_and_never_drops_release() {
        let (tx, queue) = new_queue();
        for _ in 0..10 {
            assert!(tx.enqueue_event(7, InputEvent::MouseMoveRelative { dx: 2, dy: -3 }));
        }
        assert!(tx.enqueue_event(7, InputEvent::MouseMoveAbsolute { x: 10, y: 20 }));
        assert!(tx.enqueue_event(7, InputEvent::MouseMoveAbsolute { x: 100, y: 200 }));
        assert!(tx.enqueue_event(7, InputEvent::keyboard(30, true, false)));
        let res = drain_once(&queue, true, 7, true);
        assert_eq!(res.releases, 0);
        assert_eq!(res.batches.len(), 1);
        assert_eq!(
            res.batches[0],
            vec![
                InputEvent::MouseMoveRelative { dx: 20, dy: -30 },
                InputEvent::MouseMoveAbsolute { x: 100, y: 200 },
                InputEvent::keyboard(30, true, false),
            ]
        );

        let (tx, queue) = new_queue();
        for i in 0..MAX_PENDING_INPUT_EVENTS {
            assert!(tx.enqueue_event(7, InputEvent::keyboard(i as u16, true, false)));
        }
        assert!(!tx.enqueue_event(7, InputEvent::keyboard(1, false, false)));
        tx.enqueue_release();
        tx.enqueue_region(8, (10, 20, 1920, 1080));
        tx.enqueue_event(8, InputEvent::keyboard(31, true, false));
        let res = drain_once(&queue, true, 8, true);
        assert_eq!(res.releases, 1);
        assert_eq!(res.regions, vec![(10, 20, 1920, 1080)]);
        assert_eq!(
            res.batches,
            vec![vec![InputEvent::keyboard(31, true, false)]]
        );
    }

    #[test]
    fn queue_blocks_stale_session_and_unprimed_capture() {
        let (tx, queue) = new_queue();
        assert!(tx.enqueue_event(1, InputEvent::keyboard(30, true, false)));
        let res = drain_once(&queue, true, 2, true);
        assert!(res.batches.is_empty());

        let (tx, queue) = new_queue();
        assert!(tx.enqueue_event(2, InputEvent::keyboard(30, true, false)));
        let res = drain_once(&queue, true, 2, false);
        assert!(res.batches.is_empty());

        let (tx, queue) = new_queue();
        tx.enqueue_refresh();
        tx.enqueue_refresh();
        let res = drain_once(&queue, true, 2, true);
        assert_eq!(res.refreshes, 1);
    }
}
