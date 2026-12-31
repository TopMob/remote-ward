use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

pub(super) const PING_INTERVAL: Duration =
    Duration::from_millis(core_protocol::HEARTBEAT_INTERVAL_MS);
pub(super) const SUSPECT_AFTER: Duration = Duration::from_millis(core_protocol::SESSION_SUSPECT_MS);
pub(super) const EXPIRE_AFTER: Duration =
    Duration::from_millis(core_protocol::CLIENT_SESSION_EXPIRE_MS);

pub(super) struct Heartbeat {
    origin: Instant,
    last_pong: Instant,
    feedback_rtt: Option<u32>,
    pending: VecDeque<(u32, u64)>,
    sequence: u32,
}

impl Heartbeat {
    pub fn new(now: Instant) -> Self {
        Self {
            origin: now,
            last_pong: now,
            feedback_rtt: None,
            pending: VecDeque::with_capacity(4),
            sequence: 0,
        }
    }

    pub fn ping(&mut self, now: Instant) -> (u32, u64) {
        self.sequence = self.sequence.wrapping_add(1);
        let timestamp = now.duration_since(self.origin).as_micros() as u64;
        if self.pending.len() >= 6 {
            self.pending.pop_front();
        }
        let ping = (self.sequence, timestamp);
        self.pending.push_back(ping);
        ping
    }

    pub fn retry(&mut self, ping: (u32, u64), now: Instant) -> Option<(u32, u64)> {
        if self.pending.back() != Some(&ping) {
            return None;
        }
        Some(self.ping(now))
    }

    pub fn pong(&mut self, sequence: u32, timestamp: u64, now: Instant) -> Option<u32> {
        let index = self
            .pending
            .iter()
            .position(|&p| p == (sequence, timestamp))?;
        let rtt = (now.duration_since(self.origin).as_micros() as u64).checked_sub(timestamp)?;
        self.pending.drain(..=index);
        if rtt >= SUSPECT_AFTER.as_micros() as u64 {
            return None;
        }
        self.last_pong = now;
        self.feedback_rtt = Some(rtt as u32);
        Some(rtt as u32)
    }

    pub fn take_feedback(&mut self, now: Instant) -> u32 {
        self.feedback_rtt
            .take()
            .filter(|_| now.saturating_duration_since(self.last_pong) <= PING_INTERVAL)
            .unwrap_or(0)
    }

    pub fn last_pong(&self) -> Instant {
        self.last_pong
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Starting,
    Live,
    Unreachable,
    Refreshing,
    Expired,
}

// An idle desktop is normal. Ask for a snapshot before showing a warning.
const PROBE_AFTER: Duration = Duration::from_secs(5);
const VIDEO_STALLED: Duration = Duration::from_secs(8);

#[derive(Default, Debug, Clone, Copy)]
pub(super) struct Progress {
    pub at: Option<Instant>,
    pub generation: u64,
    pub video: bool,
    pub assembled: u32,
    pub inputs: u32,
    pub decoded: u32,
    pub presented: u32,
    pub missing: u64,
    pub nacks: u32,
    pub skipped: u32,
    pub waiting_idr: bool,
    pub reference_gap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    None,
    Snapshot,
    WaitForRepair,
    WaitForKeyframe,
    ResetDecoder,
    RecreateRenderer,
}

#[derive(Default)]
pub(super) struct Visibility {
    pub occluded: bool,
    pub dxgi_occluded: bool,
    pub resized: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum View {
    Visible,
    Hidden,
    Resizing,
}

impl Visibility {
    pub fn view(&self, now: Instant, minimized: bool) -> View {
        if minimized || self.occluded || self.dxgi_occluded {
            View::Hidden
        } else if self
            .resized
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(350))
        {
            View::Resizing
        } else {
            View::Visible
        }
    }
}

pub(super) type Diagnosis = (&'static str, &'static str);

pub(super) struct Recovery {
    live: Arc<AtomicBool>,
    last_present: Instant,
    state: Status,
    deadline: Option<Instant>,
    epoch: u64,
    presented: bool,
    next_request: Instant,
    paused: Option<Instant>,
    fresh_since: Option<Instant>,
    decoder_tried: bool,
    renderer_tried: bool,
    present_error: Option<u64>,
    diagnosis: Option<Diagnosis>,
}

impl Recovery {
    pub fn new(now: Instant) -> Self {
        Self {
            live: Arc::default(),
            last_present: now,
            state: Status::Starting,
            deadline: Some(now + EXPIRE_AFTER),
            epoch: 0,
            presented: false,
            next_request: now,
            paused: None,
            fresh_since: None,
            decoder_tried: false,
            renderer_tried: false,
            present_error: None,
            diagnosis: None,
        }
    }

    pub fn status(&self) -> Status {
        self.state
    }

    pub fn live_signal(&self) -> Arc<AtomicBool> {
        self.live.clone()
    }

    fn set_status(&mut self, status: Status) {
        self.state = status;
        self.live.store(status == Status::Live, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn tick(&mut self, now: Instant, last_pong: Instant) -> Status {
        if self.state == Status::Expired {
            return self.state;
        }
        let pong_age = now.duration_since(last_pong);
        let video_fresh = self.state == Status::Live
            && now.saturating_duration_since(self.last_present) < SUSPECT_AFTER;
        if pong_age >= SUSPECT_AFTER && (!video_fresh || pong_age >= EXPIRE_AFTER) {
            let link = last_pong + EXPIRE_AFTER;
            self.deadline = Some(self.deadline.map_or(link, |d| d.min(link)));
            self.set_status(Status::Unreachable);
        } else if matches!(self.state, Status::Live | Status::Starting)
            && now.duration_since(self.last_present) >= VIDEO_STALLED
        {
            self.deadline = Some(self.last_present + EXPIRE_AFTER);
            self.epoch = self.epoch.wrapping_add(1);
            self.set_status(Status::Refreshing);
        } else if self.state == Status::Unreachable {
            self.epoch = self.epoch.wrapping_add(1);
            self.set_status(Status::Refreshing);
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.set_status(Status::Expired);
        }
        self.state
    }

    pub fn wants_snapshot(&self, now: Instant) -> bool {
        (self.state == Status::Starting
            && now.saturating_duration_since(self.last_present) >= PING_INTERVAL)
            || self.state == Status::Refreshing
            || (self.state == Status::Live && now.duration_since(self.last_present) >= PROBE_AFTER)
    }

    pub fn diagnosis(&self) -> Option<Diagnosis> {
        self.diagnosis
    }

    pub fn present_failed(&mut self, generation: u64) {
        self.present_error = Some(generation);
    }

    pub fn device_lost(&mut self, now: Instant) {
        self.fresh_since = Some(now);
        self.renderer_tried = true;
        self.diagnosis = Some(("Потеряно устройство D3D11", "Перезапуск рендера"));
    }

    pub fn accepts_frame(&self, decoded: Instant, generation: u64, current: u64) -> bool {
        !matches!(self.state, Status::Unreachable | Status::Expired)
            && self.paused.is_none()
            && generation == current
            && self.fresh_since.is_none_or(|since| decoded >= since)
    }

    pub fn poll(
        &mut self,
        now: Instant,
        last_pong: Instant,
        generation: u64,
        view: View,
        progress: Progress,
    ) -> Action {
        let previous = self.state;
        if view == View::Hidden
            && now.duration_since(last_pong) < SUSPECT_AFTER
            && matches!(
                previous,
                Status::Starting | Status::Live | Status::Refreshing
            )
        {
            self.paused.get_or_insert(now);
            return Action::None;
        }
        let resumed = if let Some(at) = self.paused.take() {
            if now.duration_since(last_pong) < SUSPECT_AFTER {
                let pause = now.saturating_duration_since(at);
                self.last_present += pause;
                if let Some(deadline) = &mut self.deadline {
                    *deadline += pause;
                }
                self.next_request = now;
                self.fresh_since = Some(now);
                true
            } else {
                false
            }
        } else {
            false
        };
        let status = self.tick(now, last_pong);
        if status == Status::Unreachable {
            self.diagnosis = Some(("Хост не отвечает", "Ожидаем восстановления связи"));
            return Action::None;
        }
        if status == Status::Expired || view == View::Hidden {
            return Action::None;
        }
        if status == Status::Refreshing && previous != status {
            self.next_request = now;
            self.fresh_since = Some(now);
        }
        if now < self.next_request || !(resumed || self.wants_snapshot(now)) {
            return Action::None;
        }
        if view == View::Resizing && !resumed && previous != Status::Unreachable {
            return Action::None;
        }
        self.next_request = now + PING_INTERVAL;
        if previous == Status::Unreachable || resumed {
            self.diagnosis = Some((
                if resumed {
                    "Окно снова видно"
                } else {
                    "Связь восстановлена"
                },
                "Запрошен свежий кадр",
            ));
            return Action::Snapshot;
        }
        if now.duration_since(self.last_present) < PROBE_AFTER {
            return Action::Snapshot;
        }
        let first = self.fresh_since.is_none();
        self.fresh_since.get_or_insert(now);
        self.classify(now, generation, progress, first)
    }

    fn classify(
        &mut self,
        now: Instant,
        generation: u64,
        progress: Progress,
        first: bool,
    ) -> Action {
        let current = progress.generation == generation
            && progress.at.is_some_and(|at| {
                at >= self.last_present && now.saturating_duration_since(at) <= PING_INTERVAL * 2
            });
        if !current || progress.presented > 0 {
            if !self.decoder_tried && !self.renderer_tried {
                self.diagnosis = Some(("Нет свежей статистики видео", "Запрошен свежий кадр"));
            }
            return Action::Snapshot;
        }
        if progress.decoded > 0 {
            if !self.renderer_tried {
                self.renderer_tried = true;
                let reason = if self.present_error == Some(generation) {
                    "Ошибка вывода кадра (Present)"
                } else {
                    "Декодирование идёт, показ остановился"
                };
                self.diagnosis = Some((reason, "Перезапуск рендера и запрос ключевого кадра"));
                return Action::RecreateRenderer;
            }
        } else if progress.waiting_idr {
            if !self.decoder_tried && !self.renderer_tried {
                let reason = if progress.skipped > 0 {
                    "Истёк срок повтора фрагментов"
                } else {
                    "Нет опорного кадра"
                };
                self.diagnosis = Some((reason, "Ключевой кадр уже запрошен"));
            }
            return Action::WaitForKeyframe;
        } else if (progress.inputs > 0 || progress.assembled > 0) && !progress.reference_gap {
            if !self.decoder_tried && !self.renderer_tried {
                self.decoder_tried = true;
                self.diagnosis = Some((
                    "Декодер не выдаёт изображение",
                    "Сброс декодера и запрос ключевого кадра",
                ));
                return Action::ResetDecoder;
            }
        } else if !self.decoder_tried && !self.renderer_tried {
            if progress.reference_gap {
                self.diagnosis = Some(("Нет опорного кадра", "Запрошен ключевой кадр"));
            } else if progress.video {
                if progress.nacks > 0
                    && progress.skipped == 0
                    && self.state == Status::Live
                    && first
                {
                    self.diagnosis = Some((
                        "Кадр собран не полностью",
                        "Запрошен повтор фрагментов (NACK)",
                    ));
                    return Action::WaitForRepair;
                }
                let reason = if progress.skipped > 0 {
                    "Истёк срок повтора фрагментов"
                } else if progress.missing > 0 {
                    "Потеряны фрагменты видео"
                } else {
                    "Видеопакеты есть, кадр не собран"
                };
                self.diagnosis = Some((reason, "Запрошен ключевой кадр"));
            } else {
                self.diagnosis = Some((
                    "Нет видеопакетов, экран мог быть неподвижен",
                    "Запрошен свежий кадр",
                ));
            }
        }
        Action::Snapshot
    }

    pub fn present(&mut self, epoch: u64, now: Instant) {
        if epoch != self.epoch
            || matches!(self.state, Status::Unreachable | Status::Expired)
            || self.paused.is_some()
        {
            return;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.set_status(Status::Expired);
            return;
        }
        self.last_present = now;
        self.fresh_since = None;
        self.decoder_tried = false;
        self.renderer_tried = false;
        self.present_error = None;
        if matches!(self.state, Status::Starting | Status::Refreshing) {
            self.set_status(Status::Live);
            self.deadline = None;
            self.presented = true;
        }
    }

    pub fn has_presented(&self) -> bool {
        self.presented
    }
}

/// Bounded exponential-backoff state machine for fullscreen auto-reconnect.
pub(super) struct AutoReconnect {
    attempt: u32,
    next_at: Instant,
    in_flight: bool,
    last_error: Option<String>,
}

impl AutoReconnect {
    pub(super) const MAX_ATTEMPTS: u32 = 5;
    const BACKOFF_MS: [u64; 5] = [500, 1_000, 2_000, 4_000, 8_000];

    pub fn new(now: Instant) -> Self {
        Self {
            attempt: 0,
            next_at: now,
            in_flight: false,
            last_error: None,
        }
    }

    pub fn poll_ready(&mut self, now: Instant) -> Option<u32> {
        if self.in_flight || self.attempt >= Self::MAX_ATTEMPTS || now < self.next_at {
            return None;
        }
        self.attempt += 1;
        self.in_flight = true;
        Some(self.attempt)
    }

    /// Returns `true` if another attempt remains, `false` when the budget is exhausted.
    pub fn on_failure(&mut self, now: Instant, error: String) -> bool {
        self.in_flight = false;
        self.last_error = Some(error);
        if self.attempt >= Self::MAX_ATTEMPTS {
            return false;
        }
        let idx = (self.attempt.saturating_sub(1) as usize).min(Self::BACKOFF_MS.len() - 1);
        self.next_at = now + Duration::from_millis(Self::BACKOFF_MS[idx]);
        true
    }

    pub fn trigger_now(&mut self, now: Instant) {
        self.attempt = 0;
        self.in_flight = false;
        self.next_at = now;
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
}

#[cfg(test)]
mod video_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_heartbeat_gets_a_distinct_retry_and_late_echo_is_ignored() {
        let t = Instant::now();
        let mut h = Heartbeat::new(t);
        let first = h.ping(t);
        let at = t + PING_INTERVAL / 2;
        let retry = h.retry(first, at).unwrap();
        assert_ne!(first, retry);
        assert!(h.retry(first, at).is_none());
        let now = at + Duration::from_millis(4);
        assert_eq!(h.pong(retry.0, retry.1, now), Some(4000));
        assert_eq!(h.pong(first.0, first.1, now), None);
        let next = h.ping(t + PING_INTERVAL);
        h.pong(next.0, next.1, t + PING_INTERVAL + Duration::from_millis(5))
            .unwrap();
        assert!(h.retry(next, t + PING_INTERVAL * 2).is_none());
    }

    #[test]
    fn only_a_fresh_outstanding_echo_counts() {
        let t = Instant::now();
        let mut h = Heartbeat::new(t);
        let a = h.ping(t);
        let b = h.ping(t + PING_INTERVAL);
        let now = t + PING_INTERVAL + Duration::from_millis(10);
        assert_eq!(h.pong(b.0, b.1 + 1, now), None);
        assert_eq!(h.pong(b.0, b.1, now), Some(10_000));
        assert_eq!(h.pong(a.0, a.1, now), None);
        assert_eq!(h.pong(b.0, b.1, now), None);
        let stale = h.ping(now);
        assert_eq!(h.pong(stale.0, stale.1, now + SUSPECT_AFTER), None);
        assert_eq!(h.last_pong(), now);
    }

    #[test]
    fn static_screen_with_pongs_stays_live() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0, t);
        for seconds in 1..120 {
            let now = t + Duration::from_secs(seconds);
            assert_eq!(r.tick(now, now), Status::Live);
            if r.wants_snapshot(now) {
                r.present(r.epoch(), now);
            }
        }
    }

    #[test]
    fn live_control_cannot_hide_a_frozen_decoder() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0, t);
        assert!(r.wants_snapshot(t + PROBE_AFTER));
        assert_eq!(
            r.tick(t + VIDEO_STALLED, t + VIDEO_STALLED),
            Status::Refreshing
        );
        r.present(0, t + VIDEO_STALLED);
        assert_eq!(r.tick(t + EXPIRE_AFTER, t + EXPIRE_AFTER), Status::Expired);
    }

    #[test]
    fn lost_video_recovers_without_reconnecting_on_new_frame() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0, t);
        let now = t + VIDEO_STALLED;
        assert_eq!(r.tick(now, now), Status::Refreshing);
        r.present(r.epoch(), now);
        assert_eq!(r.tick(t + EXPIRE_AFTER, t + EXPIRE_AFTER), Status::Live);
        assert!(!r.wants_snapshot(t + EXPIRE_AFTER));
    }

    #[test]
    fn outage_only_recovers_after_a_presentation_in_the_new_epoch() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0, t);
        assert_eq!(r.tick(t + SUSPECT_AFTER, t), Status::Unreachable);
        let recovered = t + Duration::from_secs(5);
        assert_eq!(r.tick(recovered, recovered), Status::Refreshing);
        r.present(0, t);
        assert_eq!(r.status(), Status::Refreshing);
        r.present(r.epoch(), recovered);
        assert_eq!(r.status(), Status::Live);
    }

    #[test]
    fn no_frame_or_flapping_connectivity_cannot_extend_the_deadline() {
        let t = Instant::now();
        let mut stalled = Recovery::new(t);
        assert_eq!(
            stalled.tick(t + EXPIRE_AFTER, t + EXPIRE_AFTER),
            Status::Expired
        );
        let mut r = Recovery::new(t);
        r.present(0, t);
        assert_eq!(r.tick(t + SUSPECT_AFTER, t), Status::Unreachable);
        let just_before = t + EXPIRE_AFTER - Duration::from_millis(1);
        assert_eq!(r.tick(just_before, just_before), Status::Refreshing);
        assert_eq!(r.tick(t + EXPIRE_AFTER, just_before), Status::Expired);
        r.present(r.epoch(), t + EXPIRE_AFTER);
        assert_eq!(r.status(), Status::Expired);
    }

    #[test]
    fn host_timeout_exceeds_client_expire_window() {
        const {
            assert!(
                core_protocol::HOST_SESSION_EXPIRE_MS > core_protocol::CLIENT_SESSION_EXPIRE_MS
            );
        }
        assert_eq!(
            EXPIRE_AFTER,
            Duration::from_millis(core_protocol::CLIENT_SESSION_EXPIRE_MS)
        );
    }

    #[test]
    fn live_video_survives_delayed_pong_within_expire_window() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0, t);
        let during = t + Duration::from_secs(4);
        r.present(0, t + Duration::from_secs(3));
        assert_eq!(r.tick(during, t), Status::Live);
        assert!(r.accepts_frame(during, 0, 0));
        let expired = t + EXPIRE_AFTER;
        r.present(0, expired - Duration::from_millis(500));
        assert_eq!(r.tick(expired, t), Status::Expired);
    }

    #[test]
    fn starting_defers_initial_snapshot_request() {
        let t = Instant::now();
        let r = Recovery::new(t);
        assert!(!r.wants_snapshot(t));
        assert!(r.wants_snapshot(t + PING_INTERVAL));
    }

    #[test]
    fn auto_reconnect_is_bounded_with_exponential_backoff() {
        let mut t = Instant::now();
        let mut ar = AutoReconnect::new(t);
        let expected_delays = [500u64, 1_000, 2_000, 4_000];
        for i in 1..=AutoReconnect::MAX_ATTEMPTS {
            assert_eq!(ar.poll_ready(t), Some(i));
            assert_eq!(ar.poll_ready(t), None); // in flight
            let can_continue = ar.on_failure(t, format!("err {i}"));
            if i < AutoReconnect::MAX_ATTEMPTS {
                assert!(can_continue);
                let delay = Duration::from_millis(expected_delays[(i - 1) as usize]);
                assert_eq!(ar.poll_ready(t + delay - Duration::from_millis(1)), None);
                t += delay;
            } else {
                assert!(!can_continue);
                assert_eq!(ar.poll_ready(t + Duration::from_secs(60)), None);
            }
        }
        ar.trigger_now(t);
        assert_eq!(ar.poll_ready(t), Some(1));
    }
}
