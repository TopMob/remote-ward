use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) const PING_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const SUSPECT_AFTER: Duration = Duration::from_secs(3);
const EXPIRE_AFTER: Duration = Duration::from_secs(20);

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

pub(super) struct Recovery {
    state: Status,
    deadline: Option<Instant>,
    epoch: u64,
    presented: bool,
}

impl Recovery {
    pub fn new(now: Instant) -> Self {
        Self {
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
        } else if self.state == Status::Unreachable {
            self.epoch = self.epoch.wrapping_add(1);
            self.state = Status::Refreshing;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.state = Status::Expired;
        }
        self.state
    }

    pub fn present(&mut self, epoch: u64) {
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
        r.present(0);
        for seconds in 1..120 {
            let now = t + Duration::from_secs(seconds);
            assert_eq!(r.tick(now, now), Status::Live);
        }
    }

    #[test]
    fn outage_only_recovers_after_a_presentation_in_the_new_epoch() {
        let t = Instant::now();
        let mut r = Recovery::new(t);
        r.present(0);
        assert_eq!(r.tick(t + SUSPECT_AFTER, t), Status::Unreachable);
        let recovered = t + Duration::from_secs(5);
        assert_eq!(r.tick(recovered, recovered), Status::Refreshing);
        r.present(0);
        assert_eq!(r.status(), Status::Refreshing);
        r.present(r.epoch());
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
        r.present(0);
        assert_eq!(r.tick(t + SUSPECT_AFTER, t), Status::Unreachable);
        let just_before = t + EXPIRE_AFTER - Duration::from_millis(1);
        assert_eq!(r.tick(just_before, just_before), Status::Refreshing);
        assert_eq!(r.tick(t + EXPIRE_AFTER, just_before), Status::Expired);
        r.present(r.epoch());
        assert_eq!(r.status(), Status::Expired);
    }
}
