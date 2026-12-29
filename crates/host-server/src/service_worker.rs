use host_server::{HostConfig, RemoteWardHost};
use remote_ward_service::*;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

fn attach() -> Option<(u32, WorkerEvents)> {
    let mut args = std::env::args_os().skip(2);
    let id = args.next()?.to_str()?.parse().ok()?;
    let nonce = args.next()?.to_str()?.parse().ok()?;
    if args.next().is_some() {
        return None;
    }
    Some((id, WorkerEvents::attach(id, nonce).ok()?))
}

fn available(id: u32) -> bool {
    session::on_default_desktop(id) && session::unlocked(id).unwrap_or(false)
}

pub async fn run() -> u32 {
    let Some((id, events)) = attach() else {
        return EXIT_ACCESS;
    };
    if events.stopping() || !available(id) {
        return EXIT_DESKTOP;
    }
    let Ok(config) = HostConfig::service() else {
        return EXIT_ACCESS;
    };
    let host = Arc::new(RemoteWardHost::new(config));
    let state = host.state();
    let monitor = host.clone();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let watch = std::thread::Builder::new()
        .name("service-desktop".into())
        .spawn(move || {
            let mut ready = false;
            let result = loop {
                if events.stopping() {
                    break 0;
                }
                if !available(id) {
                    break EXIT_DESKTOP;
                }
                if !ready && monitor.state().capture_primed.load(Ordering::Acquire) {
                    if events.signal_ready().is_err() {
                        break EXIT_ACCESS;
                    }
                    ready = true;
                }
                if !matches!(
                    finished.recv_timeout(Duration::from_millis(100)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    break 0;
                }
            };
            monitor.stop();
            result
        });
    let Ok(watch) = watch else { return EXIT_HOST };
    let result = host.run().await;
    drop(done);
    let reason = watch.join().unwrap_or(EXIT_HOST);
    if state.restore_failed.load(Ordering::Acquire) {
        return EXIT_RESTORE;
    }
    if let Err(e) = result {
        if e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| matches!(e.raw_os_error(), Some(10013 | 10048)))
        {
            return EXIT_BUSY;
        }
        return EXIT_HOST;
    }
    reason
}
