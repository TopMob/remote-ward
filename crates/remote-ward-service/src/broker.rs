use crate::child::Child;
use anyhow::Result;
use remote_ward_service::{installation, session, Handle};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub static STOP: AtomicBool = AtomicBool::new(false);
pub static REVOKED: AtomicU32 = AtomicU32::new(0);

struct Journal {
    dir: PathBuf,
    last: &'static str,
}

impl Journal {
    fn record(&mut self, state: &'static str) {
        if self.last == state {
            return;
        }
        let status = format!("{} {state}", std::process::id());
        if fs::write(self.dir.join("status"), &status).is_ok() {
            self.last = state;
        }
        let path = self.dir.join("service.log");
        let mut options = OpenOptions::new();
        if path.metadata().is_ok_and(|m| m.len() >= 65536) {
            options.write(true).truncate(true);
        } else {
            options.append(true);
        }
        if let Ok(mut log) = options.create(true).open(path) {
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let _ = writeln!(log, "{time} {status}");
        }
    }
}

struct Retry {
    delay: u64,
    next: Instant,
    reason: &'static str,
}

impl Retry {
    fn new(now: Instant) -> Self {
        Self {
            delay: 2,
            next: now,
            reason: "starting",
        }
    }
    fn failed(&mut self, now: Instant, reason: &'static str) {
        self.next = now + Duration::from_secs(self.delay);
        self.delay = (self.delay * 2).min(60);
        self.reason = reason;
    }
}

pub struct Broker {
    owner: String,
    journal: Journal,
    child: Option<Child>,
    retry: Retry,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Stop,
    TimedOut,
    Ready,
    Starting,
}

fn action(id: u32, active: Option<u32>, revoked: u32, ready: bool, elapsed: Duration) -> Action {
    if active != Some(id) || revoked == id {
        Action::Stop
    } else if ready {
        Action::Ready
    } else if elapsed >= Duration::from_secs(30) {
        Action::TimedOut
    } else {
        Action::Starting
    }
}

fn eligible(owner: &str) -> Result<(u32, Handle), &'static str> {
    let id = session::console().ok_or("waiting")?;
    if !session::unlocked(id).map_err(|_| "session")? {
        return Err("waiting");
    }
    let token = session::authorized_token(id, owner)
        .map_err(|_| "session")?
        .ok_or("other")?;
    Ok((id, token))
}

impl Broker {
    pub fn new() -> Result<Self> {
        let dir = installation()?;
        let mut journal = Journal { dir, last: "" };
        journal.record("starting");
        let owner = fs::read_to_string(journal.dir.join("owner.sid")).unwrap_or_default();
        let owner = owner.trim();
        if !owner.starts_with("S-1-") || !journal.dir.join("access.bin").is_file() {
            journal.record("access");
            anyhow::bail!("configuration");
        }
        let retry = Retry::new(Instant::now());
        Ok(Self {
            owner: owner.to_owned(),
            journal,
            child: None,
            retry,
        })
    }

    fn tick(&mut self) {
        let active = eligible(&self.owner);
        let revoked = REVOKED.swap(0, Ordering::AcqRel);
        if let Some(worker) = &self.child {
            let elapsed = worker.started.elapsed();
            let action = action(
                worker.id,
                active.as_ref().ok().map(|(id, _)| *id),
                revoked,
                worker.events.ready(),
                elapsed,
            );
            if action == Action::Stop {
                self.stop();
                return;
            }
            let failure = if let Some(reason) = worker.exit(Duration::ZERO) {
                self.child.take();
                if reason == "stopped" {
                    "failed"
                } else {
                    reason
                }
            } else if action == Action::TimedOut {
                self.stop();
                "timeout"
            } else {
                if action == Action::Ready {
                    self.journal.record("ready");
                    if elapsed >= Duration::from_secs(60) {
                        self.retry = Retry::new(Instant::now());
                    }
                }
                return;
            };
            self.retry.failed(Instant::now(), failure);
            self.journal.record(failure);
            return;
        }
        let (id, token) = match active {
            Ok(v) => v,
            Err(reason) => return self.journal.record(reason),
        };
        if Instant::now() < self.retry.next {
            return self.journal.record(self.retry.reason);
        }
        if STOP.load(Ordering::Acquire) || revoked == id {
            return;
        }
        self.journal.record("starting");
        match Child::spawn(&self.journal.dir, id, &self.owner, token) {
            Ok(child) => self.child = Some(child),
            Err(_) => {
                self.retry.failed(Instant::now(), "launch");
                self.journal.record("launch");
            }
        }
    }

    pub fn run(&mut self) {
        while !STOP.load(Ordering::Acquire) {
            self.tick();
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            self.journal.record("stopping");
            self.journal.record(child.stop());
        } else {
            self.journal.record("stopped");
        }
    }
}

#[test]
fn session_revocation_precedes_readiness_and_timeouts() {
    let late = Duration::from_secs(31);
    for (active, revoked) in [(None, 0), (Some(9), 0), (Some(8), 8)] {
        for ready in [true, false] {
            assert_eq!(action(8, active, revoked, ready, late), Action::Stop);
        }
    }
    assert_eq!(action(8, Some(8), 9, true, late), Action::Ready);
    assert_eq!(
        action(8, Some(8), 0, false, Duration::ZERO),
        Action::Starting
    );
    assert_eq!(action(8, Some(8), 0, false, late), Action::TimedOut);
}

#[test]
fn crash_loop_has_bounded_backoff() {
    let now = Instant::now();
    let mut retry = Retry::new(now);
    for expected in [2, 4, 8, 16, 32, 60, 60] {
        retry.failed(now, "busy");
        assert_eq!(retry.next - now, Duration::from_secs(expected));
        assert_eq!(retry.reason, "busy");
    }
}
