use crate::EncodeError;
use core_protocol::VideoCodec;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub codec: VideoCodec,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

#[derive(Clone, Copy)]
pub struct FrameInfo {
    pub session_id: u64,
    pub timestamp_us: u64,
    pub refresh: bool,
    pub settings: Settings,
}

/// Queue consumers must drop units from retired encoders before transmission.
#[derive(Clone)]
pub struct Generation(Arc<AtomicBool>);
impl Generation {
    pub fn is_active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(crate) fn retire(&self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct AccessUnit<'a> {
    pub session_id: u64,
    pub timestamp_us: u64,
    pub generation: Generation,
    pub keyframe: bool,
    pub encode_us: u64,
    pub bytes: &'a [u8],
}

/// Returns true only after the complete unit has been accepted for delivery.
pub type Output = Arc<dyn Fn(AccessUnit<'_>) -> bool + Send + Sync>;

/// A blocking backend owns its resources until encode returns. A backend
/// with deferred completion must retain its own input until the driver releases it.
pub trait Encoder<T>: Send {
    fn adapter_luid(&self) -> Option<i64> {
        None
    }
    fn reconfigure(&mut self, settings: Settings) -> Result<(), EncodeError>;
    fn encode(
        &mut self,
        frame: &T,
        refresh: bool,
        reusable: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputFormat {
    Bgra,
    Nv12,
}

pub trait EncoderFactory: Send + Sync {
    fn open(
        &self,
        device: &ID3D11Device,
        size: (u32, u32),
        format: InputFormat,
        settings: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError>;
}

pub(crate) struct Session<T> {
    encoder: Box<dyn Encoder<T>>,
    pub generation: Generation,
    applied: Settings,
    retry_update: Option<Instant>,
    last_update: Option<Instant>,
    refresh: bool,
    bytes: Vec<u8>,
}

impl<T> Session<T> {
    pub fn new(encoder: Box<dyn Encoder<T>>, applied: Settings) -> Self {
        Self {
            encoder,
            generation: Generation(Arc::new(AtomicBool::new(true))),
            applied,
            retry_update: None,
            last_update: None,
            refresh: true,
            bytes: Vec::with_capacity(256 * 1024),
        }
    }

    fn update(&mut self, target: Settings, now: Instant) -> Result<(), EncodeError> {
        if self.applied.codec != target.codec {
            return Err(EncodeError::Unsupported("codec change requires reopen"));
        }
        let old = self.applied.bitrate_kbps;
        if self.applied.fps == target.fps && target.bitrate_kbps >= old {
            let increase = target.bitrate_kbps - old;
            // Apply cuts immediately. Coalesce small increases, including the final
            // step up to a ceiling that isn't a multiple of the controller step.
            if increase == 0
                || (increase < (old / 20).clamp(1, 1_000)
                    && self.last_update.is_some_and(|last| {
                        now.saturating_duration_since(last) < Duration::from_millis(500)
                    }))
            {
                return Ok(());
            }
        }
        if self.retry_update.is_some_and(|t| t > now) {
            return Ok(());
        }
        match self.encoder.reconfigure(target) {
            Ok(()) => {
                self.applied = target;
                self.last_update = Some(now);
                self.retry_update = None;
            }
            Err(e @ EncodeError::DeviceLost) => return Err(e),
            Err(error) => {
                tracing::warn!(%error,?target,"rate update rejected");
                self.retry_update = Some(now + Duration::from_secs(2));
            }
        }
        Ok(())
    }

    pub fn process(
        &mut self,
        frame: &T,
        reusable: bool,
        info: FrameInfo,
        output: &Output,
    ) -> Result<(), EncodeError> {
        self.refresh |= info.refresh;
        self.update(info.settings, Instant::now())?;
        self.bytes.clear();
        let (keyframe, encode_us) =
            match self
                .encoder
                .encode(frame, self.refresh, reusable, &mut self.bytes)
            {
                Err(EncodeError::Busy) => return Ok(()),
                other => other?,
            };
        if self.bytes.is_empty() || (self.refresh && !keyframe) {
            self.refresh = true;
            return Err(EncodeError::ProcessOutputFailed(
                "missing complete refresh unit".into(),
            ));
        }
        if !self.generation.is_active() {
            return Ok(());
        }
        self.refresh = !output(AccessUnit {
            generation: self.generation.clone(),
            session_id: info.session_id,
            timestamp_us: info.timestamp_us,
            keyframe,
            encode_us,
            bytes: &self.bytes,
        });
        Ok(())
    }
}

impl<T> Drop for Session<T> {
    fn drop(&mut self) {
        self.generation.retire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    struct Fake {
        busy: bool,
        updates: Arc<Mutex<Vec<Settings>>>,
        refreshes: Arc<Mutex<Vec<bool>>>,
    }
    impl Encoder<()> for Fake {
        fn reconfigure(&mut self, s: Settings) -> Result<(), EncodeError> {
            self.updates.lock().unwrap().push(s);
            if s.fps == 90 {
                Err(EncodeError::Unsupported("fps"))
            } else {
                Ok(())
            }
        }
        fn encode(
            &mut self,
            _: &(),
            refresh: bool,
            _: bool,
            bytes: &mut Vec<u8>,
        ) -> Result<(bool, u64), EncodeError> {
            self.refreshes.lock().unwrap().push(refresh);
            if std::mem::take(&mut self.busy) {
                return Err(EncodeError::Busy);
            }
            bytes.push(1);
            Ok((refresh, 1))
        }
    }
    #[test]
    fn reset_retires_output_already_queued() {
        let fake = Fake {
            busy: false,
            updates: Default::default(),
            refreshes: Default::default(),
        };
        let settings = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 20000,
            fps: 60,
        };
        let mut session = Session::new(Box::new(fake), settings);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let sink: Output = Arc::new(move |u| tx.send(u.generation).is_ok());
        session
            .process(
                &(),
                false,
                FrameInfo {
                    session_id: 1,
                    refresh: false,
                    settings,
                    timestamp_us: 0,
                },
                &sink,
            )
            .unwrap();
        let lease = rx.recv().unwrap();
        assert!(lease.is_active());
        drop(session);
        assert!(!lease.is_active());
    }

    #[test]
    fn refresh_survives_busy_and_delivery_failure_and_rate_is_transactional() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let initial = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 20000,
            fps: 60,
        };
        let fake = Fake {
            busy: true,
            updates: updates.clone(),
            refreshes: requests.clone(),
        };
        let mut session = Session::new(Box::new(fake), initial);
        let sink: Output = Arc::new(|unit| unit.timestamp_us >= 2);
        for i in 0..4 {
            session
                .process(
                    &(),
                    false,
                    FrameInfo {
                        session_id: 1,
                        timestamp_us: i,
                        refresh: false,
                        settings: initial,
                    },
                    &sink,
                )
                .unwrap();
        }
        assert_eq!(*requests.lock().unwrap(), [true, true, true, false]);
        let now = Instant::now();
        let bad = Settings { fps: 90, ..initial };
        session.update(bad, now).unwrap();
        session.update(bad, now + Duration::from_secs(1)).unwrap();
        assert_eq!(session.applied, initial);
        let good = Settings {
            fps: 120,
            ..initial
        };
        session.update(good, now + Duration::from_secs(2)).unwrap();
        assert_eq!(*updates.lock().unwrap(), [bad, good]);
        assert_eq!(session.applied, good);
    }

    #[test]
    fn low_rate_cuts_are_immediate_and_small_increases_eventually_apply() {
        let initial = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 2000,
            fps: 15,
        };
        let fake = Fake {
            busy: false,
            updates: Default::default(),
            refreshes: Default::default(),
        };
        let mut session = Session::new(Box::new(fake), initial);
        let now = Instant::now();
        let lower = Settings {
            bitrate_kbps: 1950,
            ..initial
        };
        session.update(lower, now).unwrap();
        session.update(initial, now).unwrap();
        assert_eq!(session.applied, lower);
        session
            .update(initial, now + Duration::from_millis(500))
            .unwrap();
        assert_eq!(session.applied, initial);
    }
}
