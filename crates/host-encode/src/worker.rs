use crate::{session::Session, EncodeError, FrameInfo, Output};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    Arc,
};
use std::thread;

struct Job<T> {
    surface: T,
    info: FrameInfo,
    output: Output,
}

/// The two owned slots bound both GPU memory and outstanding work. Only the
/// worker gives a submitted slot back, after the backend has finished reading.
pub(crate) struct Worker<T> {
    submit: Option<SyncSender<Job<T>>>,
    free: Receiver<T>,
    spare: Option<T>,
    live: Arc<AtomicBool>,
    generation: crate::Generation,
    stopped: Receiver<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Worker<T> {
    pub fn start(mut session: Session<T>, slots: [T; 2]) -> Result<Self, std::io::Error> {
        let (submit, queue) = mpsc::sync_channel::<Job<T>>(1);
        let (release, free) = mpsc::sync_channel(2);
        for slot in slots {
            let _ = release.try_send(slot);
        }
        let live = Arc::new(AtomicBool::new(true));
        let running = live.clone();
        let generation = session.generation.clone();
        let (done, stopped) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("video-encode".into())
            .spawn(move || {
                while let Ok(job) = queue.recv() {
                    if !running.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = session.process(&job.surface, true, job.info, &job.output) {
                        tracing::warn!(%error,"encode worker stopped");
                        break;
                    }
                    if release.try_send(job.surface).is_err() {
                        break;
                    }
                }
                running.store(false, Ordering::Release);
                drop(session);
                let _ = done.send(());
            })?;
        Ok(Self {
            submit: Some(submit),
            free,
            spare: None,
            live,
            generation,
            stopped,
            thread: Some(thread),
        })
    }

    pub fn submit(
        &mut self,
        info: FrameInfo,
        output: Output,
        copy: impl FnOnce(&T) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError> {
        if !self.live.load(Ordering::Acquire) {
            return Err(EncodeError::WorkerStopped);
        }
        let surface = match self.spare.take() {
            Some(t) => t,
            None => match self.free.try_recv() {
                Ok(t) => t,
                Err(TryRecvError::Empty) => return Err(EncodeError::Busy),
                Err(TryRecvError::Disconnected) => return Err(EncodeError::WorkerStopped),
            },
        };
        if let Err(error) = copy(&surface) {
            self.spare = Some(surface);
            return Err(error);
        }
        match self.submit.as_ref().unwrap().try_send(Job {
            surface,
            info,
            output,
        }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(job)) => {
                self.spare = Some(job.surface);
                Err(EncodeError::Busy)
            }
            Err(TrySendError::Disconnected(_)) => Err(EncodeError::WorkerStopped),
        }
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.generation.retire();
        self.live.store(false, Ordering::Release);
        self.submit.take();
        if let Some(thread) = self.thread.take() {
            // Native calls cannot be cancelled safely. A stuck worker retains its
            // own resources and can never publish into a later generation.
            if matches!(
                self.stopped
                    .recv_timeout(std::time::Duration::from_millis(250)),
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
    use std::time::Duration;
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
        let output: Output = Arc::new(move |u| delivered.send((u.bytes[0], u.keyframe)).is_ok());
        let timeout = Duration::from_secs(2);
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
        worker
            .submit(info, output.clone(), |s| {
                assert_eq!(*s, 2);
                Ok(())
            })
            .unwrap();
        assert!(matches!(
            worker.submit(info, output, |_| panic!("reused live texture")),
            Err(EncodeError::Busy)
        ));
        tx.send(()).unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 2);
        tx.send(()).unwrap();
        assert_eq!(results.recv_timeout(timeout).unwrap(), (1, true));
        assert_eq!(results.recv_timeout(timeout).unwrap(), (2, false));
        drop(worker);
    }
}
