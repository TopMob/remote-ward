use crate::{session::Session, EncodeError, FrameInfo, Output};
use crossbeam_channel::TryRecvError;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

const WORKER_DROP_WAIT: Duration = Duration::from_millis(150);

struct Job<T> {
    surface: T,
    info: FrameInfo,
    output: Output,
}

struct WorkerExitGuard {
    live: Arc<AtomicBool>,
    done: mpsc::SyncSender<()>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        let _ = self.done.send(());
    }
}

/// The two owned slots bound both GPU memory and outstanding work. Only the
/// worker gives a submitted slot back, after the backend has finished reading.
pub(crate) struct Worker<T> {
    submit: Option<crossbeam_channel::Sender<Job<T>>>,
    pending: crossbeam_channel::Receiver<Job<T>>,
    free: crossbeam_channel::Receiver<T>,
    spare: Option<T>,
    pending_refresh: bool,
    resumable: Arc<AtomicBool>,
    live: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<EncodeError>>>,
    generation: crate::Generation,
    stopped: Receiver<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Worker<T> {
    pub fn start(session: Session<T>, slots: [T; 2]) -> Result<Self, std::io::Error> {
        let (submit, queue) = crossbeam_channel::bounded::<Job<T>>(1);
        let pending = queue.clone();
        let (release, free) = crossbeam_channel::bounded(slots.len());
        for slot in slots {
            let _ = release.try_send(slot);
        }
        let live = Arc::new(AtomicBool::new(true));
        let running = live.clone();
        let resumable = Arc::new(AtomicBool::new(session.can_resume()));
        let ready = resumable.clone();
        let last_error = Arc::new(Mutex::new(None));
        let worker_error = last_error.clone();
        let generation = session.generation.clone();
        let (done, stopped) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("video-encode".into())
            .spawn(move || {
                // Declare `session` after `_exit` so it drops before the owner is notified.
                let _exit = WorkerExitGuard {
                    live: running.clone(),
                    done,
                };
                let mut session = session;
                while let Ok(job) = queue.recv() {
                    if !running.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = session.process(&job.surface, true, job.info, &job.output) {
                        tracing::warn!(%error,"encode worker stopped");
                        *worker_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
                        break;
                    }
                    ready.store(session.can_resume(), Ordering::Release);
                    if release.try_send(job.surface).is_err() {
                        break;
                    }
                }
                running.store(false, Ordering::Release);
                drop(session);
            })?;
        Ok(Self {
            submit: Some(submit),
            pending,
            free,
            spare: None,
            pending_refresh: false,
            resumable,
            live,
            last_error,
            generation,
            stopped,
            thread: Some(thread),
        })
    }

    pub fn retire(&self) {
        self.generation.retire();
        self.live.store(false, Ordering::Release);
    }

    pub fn can_resume(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && self.free.is_full()
            && self.resumable.load(Ordering::Acquire)
    }

    fn take_stop_error(&self) -> EncodeError {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or(EncodeError::WorkerStopped)
    }

    pub fn submit(
        &mut self,
        mut info: FrameInfo,
        output: Output,
        copy: impl FnOnce(&T) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError> {
        if !self.live.load(Ordering::Acquire) {
            return Err(self.take_stop_error());
        }
        // Receiving the pending job transfers exclusive ownership. A slot already
        // claimed by the encoder can only return via the release channel.
        let mut combined_refresh = info.refresh | self.pending_refresh;
        let surface = if let Ok(old) = self.pending.try_recv() {
            combined_refresh |= old.info.refresh;
            old.surface
        } else {
            match self.spare.take() {
                Some(t) => t,
                None => match self.free.try_recv() {
                    Ok(t) => t,
                    Err(TryRecvError::Empty) => return Err(EncodeError::Busy),
                    Err(TryRecvError::Disconnected) => return Err(self.take_stop_error()),
                },
            }
        };
        if let Err(error) = copy(&surface) {
            self.pending_refresh = combined_refresh;
            self.spare = Some(surface);
            return Err(error);
        }
        self.pending_refresh = false;
        info.refresh = combined_refresh;
        // There is only one submitter and it drained the one-slot queue above.
        self.submit
            .as_ref()
            .unwrap()
            .try_send(Job {
                surface,
                info,
                output,
            })
            .map_err(|_| self.take_stop_error())
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.generation.retire();
        self.live.store(false, Ordering::Release);
        self.submit.take();
        if let Some(thread) = self.thread.take() {
            // Native calls cannot be cancelled safely. Wait up to the backend
            // cancellation bound; a stuck worker retains its own resources and
            // can never publish into a later generation.
            if matches!(
                self.stopped.recv_timeout(WORKER_DROP_WAIT),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                tracing::warn!("retired encode worker still waiting for driver");
            } else {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Encoder, Settings};
    use core_protocol::VideoCodec;
    use std::{sync::mpsc::SyncSender, time::Duration};
    struct Delayed {
        started: SyncSender<u8>,
        finish: Receiver<()>,
    }
    impl Encoder<u8> for Delayed {
        fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
            Ok(())
        }
        fn encode(
            &mut self,
            slot: &u8,
            idr: bool,
            _: bool,
            bytes: &mut Vec<u8>,
        ) -> Result<(bool, u64), EncodeError> {
            self.started.send(*slot).unwrap();
            self.finish
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| EncodeError::WorkerStopped)?;
            bytes.push(*slot);
            Ok((idr, 0))
        }
    }
    #[test]
    fn delayed_completion_bounds_admission_and_preserves_leases() {
        let (started, rx) = mpsc::sync_channel(2);
        let (tx, finish) = mpsc::sync_channel(2);
        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 20000,
        };
        let info = FrameInfo {
            session_id: 1,
            refresh: false,
            timestamp_us: 0,
            settings,
        };
        let mut worker = Worker::start(
            Session::new(Box::new(Delayed { started, finish }), settings),
            [1, 2],
        )
        .unwrap();
        let (delivered, results) = mpsc::sync_channel(2);
        let output: Output = Arc::new(move |u| {
            delivered
                .send((u.bytes[0], u.keyframe, u.timestamp_us))
                .is_ok()
        });
        let timeout = Duration::from_secs(2);
        assert!(worker.can_resume());
        // A failed conversion must return its slot without waking the encoder.
        assert!(matches!(
            worker.submit(info, output.clone(), |_| Err(EncodeError::DeviceLost)),
            Err(EncodeError::DeviceLost)
        ));
        assert!(rx.try_recv().is_err());
        worker
            .submit(info, output.clone(), |s| {
                assert_eq!(*s, 1);
                Ok(())
            })
            .unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 1);
        assert!(!worker.can_resume());
        worker
            .submit(
                FrameInfo {
                    refresh: true,
                    ..info
                },
                output.clone(),
                |s| {
                    assert_eq!(*s, 2);
                    Ok(())
                },
            )
            .unwrap();
        // A failed replacement copy must preserve the drained pending refresh flag.
        assert!(matches!(
            worker.submit(
                FrameInfo {
                    timestamp_us: 20,
                    refresh: false,
                    ..info
                },
                output.clone(),
                |slot| {
                    assert_eq!(*slot, 2, "reused a live texture");
                    Err(EncodeError::Unsupported("transient copy failure"))
                },
            ),
            Err(EncodeError::Unsupported(_))
        ));
        worker
            .submit(
                FrameInfo {
                    timestamp_us: 25,
                    refresh: false,
                    ..info
                },
                output,
                |slot| {
                    assert_eq!(*slot, 2, "reused a live texture");
                    Ok(())
                },
            )
            .unwrap();
        tx.send(()).unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 2);
        tx.send(()).unwrap();
        assert_eq!(results.recv_timeout(timeout).unwrap(), (1, true, 0));
        assert_eq!(results.recv_timeout(timeout).unwrap(), (2, true, 25));
        drop(worker);
    }

    #[test]
    fn worker_surfaces_exact_stop_error() {
        struct LosingEncoder;
        impl Encoder<u8> for LosingEncoder {
            fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
                Ok(())
            }
            fn encode(
                &mut self,
                _: &u8,
                _: bool,
                _: bool,
                _: &mut Vec<u8>,
            ) -> Result<(bool, u64), EncodeError> {
                Err(EncodeError::DeviceLost)
            }
        }

        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 10_000,
        };
        let info = FrameInfo {
            session_id: 1,
            refresh: false,
            timestamp_us: 0,
            settings,
        };
        let mut worker =
            Worker::start(Session::new(Box::new(LosingEncoder), settings), [1, 2]).unwrap();
        let output: Output = Arc::new(|_| true);
        worker.submit(info, output.clone(), |_| Ok(())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while worker.live.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(
            worker.submit(info, output, |_| Ok(())),
            Err(EncodeError::DeviceLost)
        ));
    }
}
