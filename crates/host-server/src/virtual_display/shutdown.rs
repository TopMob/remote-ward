use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::BOOL;
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
};

struct Shutdown {
    requested: AtomicBool,
    hosts: AtomicUsize,
}

impl Shutdown {
    const fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            hosts: AtomicUsize::new(0),
        }
    }

    fn request_and_wait(&self, budget: Duration) {
        self.requested.store(true, Ordering::Release);
        let start = Instant::now();
        while self.hosts.load(Ordering::Acquire) != 0 && start.elapsed() < budget {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

static SHUTDOWN: Shutdown = Shutdown::new();

unsafe extern "system" fn console_close(kind: u32) -> BOOL {
    if matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        SHUTDOWN.request_and_wait(Duration::from_secs(4));
    }
    false.into()
}

pub struct ConsoleGuard(());

impl ConsoleGuard {
    pub fn install() -> windows::core::Result<Self> {
        SHUTDOWN.hosts.fetch_add(1, Ordering::AcqRel);
        // SAFETY: The static function and the atomics it uses outlive registration.
        if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_close), true) } {
            SHUTDOWN.hosts.fetch_sub(1, Ordering::AcqRel);
            return Err(e);
        }
        Ok(Self(()))
    }

    pub(crate) fn closing() -> bool {
        SHUTDOWN.requested.load(Ordering::Acquire)
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        SHUTDOWN.hosts.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: This guard owns one successful registration of the static callback.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_close), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_waits_for_the_host_and_can_time_out() {
        let state = Shutdown::new();
        state.hosts.store(1, Ordering::Relaxed);
        std::thread::scope(|scope| {
            let handler = scope.spawn(|| state.request_and_wait(Duration::from_secs(3)));
            let start = Instant::now();
            while !state.requested.load(Ordering::Acquire) {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            assert!(!handler.is_finished());
            state.hosts.store(0, Ordering::Release);
            handler.join().unwrap();
        });
        state.hosts.store(1, Ordering::Relaxed);
        state.request_and_wait(Duration::ZERO);
        assert_eq!(state.hosts.load(Ordering::Relaxed), 1);
    }
}
