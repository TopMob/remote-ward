use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) const PING_INTERVAL: Duration =
    Duration::from_millis(core_protocol::HEARTBEAT_INTERVAL_MS);
pub(super) const SUSPECT_AFTER: Duration = Duration::from_millis(core_protocol::SESSION_SUSPECT_MS);
pub(super) const EXPIRE_AFTER: Duration =
    Duration::from_millis(core_protocol::CLIENT_SESSION_EXPIRE_MS);

pub(super) struct Heartbeat {
    origin: Instant,
    last_pong: Instant,
    pending: VecDeque<(u32, u64)>,
    sequence: u32,
}

impl Heartbeat {
    pub fn new(now: Instant) -> Self {
        Self {
            origin: now,
            last_pong: now,
            pending: VecDeque::with_capacity(4),
            sequence: 0,
        }
    }

    pub fn ping(&mut self, now: Instant) -> (u32, u64) {
        self.sequence = self.sequence.wrapping_add(1);
        let timestamp = now.duration_since(self.origin).as_micros() as u64;
        if self.pending.len() >= 4 {
            self.pending.pop_front();
        }
        let ping = (self.sequence, timestamp);
        self.pending.push_back(ping);
        ping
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
        Some(rtt as u32)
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

pub(super) struct Recovery {
    last_present: Instant,
    state: Status,
    deadline: Option<Instant>,
    epoch: u64,
    presented: bool,
}

impl Recovery {
    pub fn new(now: Instant) -> Self {
        Self {
            last_present: now,
            state: Status::Starting,
            deadline: Some(now + EXPIRE_AFTER),
            epoch: 0,
            presented: false,
        }
    }

    pub fn status(&self) -> Status {
        self.state
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn tick(&mut self, now: Instant, last_pong: Instant) -> Status {
        if self.state == Status::Expired {
            return self.state;
        }
        if now.duration_since(last_pong) >= SUSPECT_AFTER {
            self.deadline.get_or_insert(last_pong + EXPIRE_AFTER);
            self.state = Status::Unreachable;
        } else if self.state == Status::Live
            && now.duration_since(self.last_present) >= VIDEO_STALLED
        {
            self.deadline = Some(self.last_present + EXPIRE_AFTER);
            self.epoch = self.epoch.wrapping_add(1);
            self.state = Status::Refreshing;
        } else if self.state == Status::Unreachable {
            self.epoch = self.epoch.wrapping_add(1);
            self.state = Status::Refreshing;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.state = Status::Expired;
        }
        self.state
    }

    pub fn wants_snapshot(&self, now: Instant) -> bool {
        matches!(self.state, Status::Starting | Status::Refreshing)
            || (self.state == Status::Live && now.duration_since(self.last_present) >= PROBE_AFTER)
    }

    pub fn present(&mut self, epoch: u64, now: Instant) {
        if epoch == self.epoch && self.state != Status::Expired {
            self.last_present = now;
        }
        if epoch == self.epoch && matches!(self.state, Status::Starting | Status::Refreshing) {
            self.state = Status::Live;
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
mod tests {
    use super::*;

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
