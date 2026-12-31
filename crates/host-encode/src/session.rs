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
    fn can_resume(&self) -> bool {
        true
    }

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

const MAX_REFRESH_MISSES: u8 = 2;
const MAX_CONSECUTIVE_BUSY: u32 = 30;

pub(crate) struct Session<T> {
    encoder: Box<dyn Encoder<T>>,
    pub generation: Generation,
    applied: Settings,
    retry_update: Option<Instant>,
    last_failed_update: Option<Settings>,
    last_update: Option<Instant>,
    refresh: bool,
    missed_refresh: u8,
    consecutive_busy: u32,
    bytes: Vec<u8>,
}

impl<T> Session<T> {
    pub(crate) fn can_resume(&self) -> bool {
        self.consecutive_busy == 0
            && self.missed_refresh == 0
            && self.retry_update.is_none()
            && self.encoder.can_resume()
    }

    pub fn new(encoder: Box<dyn Encoder<T>>, applied: Settings) -> Self {
        Self {
            encoder,
            generation: Generation(Arc::new(AtomicBool::new(true))),
            applied,
            retry_update: None,
            last_failed_update: None,
            last_update: None,
            refresh: true,
            missed_refresh: 0,
            consecutive_busy: 0,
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
        let is_reduction = target.bitrate_kbps < old || target.fps < self.applied.fps;
        let lower_than_failed = self.last_failed_update.is_none_or(|failed| {
            target.bitrate_kbps < failed.bitrate_kbps || target.fps < failed.fps
        });
        if self.retry_update.is_some_and(|t| t > now) && !(is_reduction && lower_than_failed) {
            return Ok(());
        }
        match self.encoder.reconfigure(target) {
            Ok(()) => {
                self.applied = target;
                self.last_update = Some(now);
                self.retry_update = None;
                self.last_failed_update = None;
            }
            Err(e @ EncodeError::DeviceLost) => return Err(e),
            Err(error) => {
                tracing::warn!(%error,?target,"rate update rejected");
                self.retry_update = Some(now + Duration::from_secs(2));
                self.last_failed_update = Some(target);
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
                Err(EncodeError::Busy) => {
                    self.consecutive_busy = self.consecutive_busy.saturating_add(1);
                    if self.consecutive_busy >= MAX_CONSECUTIVE_BUSY {
                        return Err(EncodeError::Timeout("encoder stalled while busy"));
                    }
                    return Ok(());
                }
                other => other?,
            };
        self.consecutive_busy = 0;
        if self.bytes.is_empty() {
            self.refresh = true;
            return Err(EncodeError::ProcessOutputFailed(
                "missing complete refresh unit".into(),
            ));
        }
        if self.refresh && !keyframe {
            self.missed_refresh = self.missed_refresh.saturating_add(1);
            if self.missed_refresh <= MAX_REFRESH_MISSES {
                tracing::debug!(
                    missed = self.missed_refresh,
                    "encoder delayed requested keyframe"
                );
                return Ok(());
            }
            return Err(EncodeError::ProcessOutputFailed(
                "missing complete refresh unit".into(),
            ));
        }
        self.missed_refresh = 0;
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
            assert_eq!(session.can_resume(), i != 0);
        }
        assert_eq!(*requests.lock().unwrap(), [true, true, true, false]);
        let now = Instant::now();
        let bad = Settings { fps: 90, ..initial };
        session.update(bad, now).unwrap();
        assert!(!session.can_resume());
        session.update(bad, now + Duration::from_secs(1)).unwrap();
        assert_eq!(session.applied, initial);
        let good = Settings {
            fps: 120,
            ..initial
        };
        session.update(good, now + Duration::from_secs(2)).unwrap();
        assert_eq!(*updates.lock().unwrap(), [bad, good]);
        assert_eq!(session.applied, good);
        assert!(session.can_resume());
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

    #[test]
    fn urgent_reductions_bypass_update_backoff_without_spamming_same_failure() {
        struct Rejecting {
            calls: Arc<Mutex<Vec<Settings>>>,
            fail_all: bool,
        }
        impl Encoder<()> for Rejecting {
            fn reconfigure(&mut self, s: Settings) -> Result<(), EncodeError> {
                self.calls.lock().unwrap().push(s);
                if self.fail_all || s.fps == 90 {
                    Err(EncodeError::Unsupported("rejected"))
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
                bytes.push(1);
                Ok((refresh, 1))
            }
        }

        let initial = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 20_000,
            fps: 60,
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut session = Session::new(
            Box::new(Rejecting {
                calls: calls.clone(),
                fail_all: false,
            }),
            initial,
        );
        let now = Instant::now();
        let bad_fps = Settings { fps: 90, ..initial };
        let cut = Settings {
            bitrate_kbps: 10_000,
            ..initial
        };
        session.update(bad_fps, now).unwrap();
        session
            .update(cut, now + Duration::from_millis(50))
            .unwrap();
        assert_eq!(session.applied, cut);
        assert_eq!(*calls.lock().unwrap(), [bad_fps, cut]);

        let calls_failing = Arc::new(Mutex::new(Vec::new()));
        let mut failing = Session::new(
            Box::new(Rejecting {
                calls: calls_failing.clone(),
                fail_all: true,
            }),
            initial,
        );
        let lower_cut = Settings {
            bitrate_kbps: 5_000,
            ..initial
        };
        failing.update(cut, now).unwrap();
        failing
            .update(cut, now + Duration::from_millis(10))
            .unwrap();
        failing
            .update(lower_cut, now + Duration::from_millis(20))
            .unwrap();
        assert_eq!(*calls_failing.lock().unwrap(), [cut, lower_cut]);
    }

    #[test]
    fn delayed_refresh_grace_and_repeated_busy_limit() {
        struct Scripted {
            keyframes: Vec<bool>,
            busy_remaining: u32,
        }
        impl Encoder<()> for Scripted {
            fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
                Ok(())
            }
            fn encode(
                &mut self,
                _: &(),
                _: bool,
                _: bool,
                bytes: &mut Vec<u8>,
            ) -> Result<(bool, u64), EncodeError> {
                if self.busy_remaining > 0 {
                    self.busy_remaining -= 1;
                    return Err(EncodeError::Busy);
                }
                bytes.push(1);
                Ok((self.keyframes.remove(0), 1))
            }
        }

        let settings = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 10_000,
            fps: 60,
        };
        let info = FrameInfo {
            session_id: 1,
            timestamp_us: 0,
            refresh: false,
            settings,
        };
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink_log = delivered.clone();
        let sink: Output = Arc::new(move |u| {
            sink_log.lock().unwrap().push(u.keyframe);
            true
        });

        // Two missed keyframes during refresh are tolerated; the third recovers.
        let mut recover = Session::new(
            Box::new(Scripted {
                keyframes: vec![false, false, true, false],
                busy_remaining: 0,
            }),
            settings,
        );
        for _ in 0..4 {
            recover.process(&(), false, info, &sink).unwrap();
        }
        assert_eq!(*delivered.lock().unwrap(), [true, false]);

        // Exceeding the grace window fails the session.
        let mut stuck = Session::new(
            Box::new(Scripted {
                keyframes: vec![false, false, false],
                busy_remaining: 0,
            }),
            settings,
        );
        assert!(stuck.process(&(), false, info, &sink).is_ok());
        assert!(stuck.process(&(), false, info, &sink).is_ok());
        assert!(matches!(
            stuck.process(&(), false, info, &sink),
            Err(EncodeError::ProcessOutputFailed(_))
        ));

        // Sustained Busy responses eventually time out instead of stalling forever.
        let mut wedged = Session::new(
            Box::new(Scripted {
                keyframes: vec![],
                busy_remaining: MAX_CONSECUTIVE_BUSY,
            }),
            settings,
        );
        for _ in 0..MAX_CONSECUTIVE_BUSY - 1 {
            assert!(wedged.process(&(), false, info, &sink).is_ok());
        }
        assert!(matches!(
            wedged.process(&(), false, info, &sink),
            Err(EncodeError::Timeout(_))
        ));
    }
}
