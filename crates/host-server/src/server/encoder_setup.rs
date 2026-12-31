use super::*;
use tokio::sync::{oneshot, OwnedSemaphorePermit};

const REPLY_RESERVE: Duration = Duration::from_millis(500);
pub(super) const CAPTURE_PENDING: &str = "waiting for capture device";

pub(super) fn with_capture<T>(
    pending: &dyn Fn() -> bool,
    mut prepare: impl FnMut() -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    while pending() {
        match prepare() {
            Err(CAPTURE_PENDING) => std::thread::sleep(Duration::from_millis(20)),
            result => return result,
        }
    }
    Err("expired handshake")
}

pub(super) fn profile(value: &str) -> Option<(StreamSize, Settings)> {
    let mut args = value.split(',');
    let codec = match args.next()? {
        "h264" => VideoCodec::H264,
        "hevc" => VideoCodec::HEVC,
        _ => return None,
    };
    let fps = args.next()?.parse().ok()?;
    let rate = args.next()?.parse().ok()?;
    let limit = match args.next()? {
        "native" => StreamSize::Native,
        "540p" => StreamSize::P540,
        "720p" => StreamSize::P720,
        _ => return None,
    };
    if args.next().is_some()
        || !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&fps)
        || !(core_protocol::MIN_VIDEO_KBPS..=core_protocol::MAX_VIDEO_KBPS).contains(&rate)
    {
        return None;
    }
    Some((
        limit,
        Settings {
            codec,
            fps,
            bitrate_kbps: initial_video_budget(rate, fps),
        },
    ))
}

#[derive(Default)]
pub(super) struct Exchange {
    last: Option<(Offer, Instant)>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Offer {
    src: SocketAddr,
    port: u16,
    session: u64,
    codecs: [bool; 2],
    preferred: Option<VideoCodec>,
    fps: u32,
    limits: (Option<u32>, StreamSize),
}

impl Exchange {
    pub(super) fn deadline(
        &mut self,
        src: SocketAddr,
        hello: &core_protocol::ClientHello,
        session: u64,
        limits: (Option<u32>, StreamSize),
        now: Instant,
    ) -> Option<Instant> {
        let offer = Offer {
            src,
            port: hello.video_port,
            session,
            codecs: [VideoCodec::H264, VideoCodec::HEVC]
                .map(|c| hello.supported_codecs.contains(&c)),
            preferred: hello.preferred_codec,
            fps: hello.target_fps,
            limits,
        };
        let total = Duration::from_millis(core_protocol::HELLO_RESPONSE_WAITS_MS.iter().sum());
        let end = match self.last {
            Some((previous, end)) if previous == offer && now < end => end,
            _ => now + total,
        };
        self.last = Some((offer, end));
        let deadline = end - REPLY_RESERVE;
        (now < deadline).then_some(deadline)
    }
}

pub(super) async fn run<T: Send + 'static>(
    deadline: Instant,
    permit: OwnedSemaphorePermit,
    prepare: impl FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
) -> Result<T, &'static str> {
    let (sender, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("encoder-setup".into())
        .spawn(move || {
            let _permit = permit;
            let current = || !sender.is_closed() && Instant::now() < deadline;
            if current() {
                let result = prepare(&current);
                let _ = sender.send(result);
            }
        })
        .map_err(|_| "cannot start encoder preparation")?;
    tokio::time::timeout_at(deadline.into(), receiver)
        .await
        .map_err(|_| "encoder preparation deadline")?
        .map_err(|_| "encoder preparation stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Semaphore;

    #[test]
    fn capture_wait_retries_only_temporary_unavailability_and_honors_cancellation() {
        let mut results = [Err(CAPTURE_PENDING), Ok(42)].into_iter();
        assert_eq!(with_capture(&|| true, || results.next().unwrap()), Ok(42));
        let mut results = [Err("no common encoder")].into_iter();
        assert_eq!(
            with_capture::<()>(&|| true, || results.next().unwrap()),
            Err("no common encoder")
        );
        let pending = AtomicBool::new(true);
        assert_eq!(
            with_capture::<()>(&|| pending.load(Ordering::Acquire), || {
                assert!(pending.swap(false, Ordering::AcqRel));
                Err(CAPTURE_PENDING)
            }),
            Err("expired handshake")
        );
    }

    #[test]
    fn probe_matches_negotiated_limits_and_rejects_bad_requests() {
        assert_eq!(
            profile("hevc,120,15000,720p"),
            Some((
                StreamSize::P720,
                Settings {
                    codec: VideoCodec::HEVC,
                    fps: 120,
                    bitrate_kbps: initial_video_budget(15000, 120)
                }
            ))
        );
        for value in [
            "",
            "av1,60,15000,720p",
            "h264,0,15000,540p",
            "h264,60,999,native",
            "h264,60,15000,1080p",
            "hevc,120,15000,720p,",
        ] {
            assert!(profile(value).is_none());
        }
    }

    #[test]
    fn repeated_hello_cannot_extend_the_four_second_exchange() {
        let mut exchange = Exchange::default();
        let src = "127.0.0.1:48001".parse().unwrap();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut hello = core_protocol::ClientHello {
            supported_codecs: vec![VideoCodec::H264, VideoCodec::HEVC],
            ..Default::default()
        };
        let limits = (None, StreamSize::Native);
        for elapsed in [0, 300, 1000, 2000, 3000, 3499] {
            assert_eq!(
                exchange.deadline(src, &hello, 0, limits, at(elapsed)),
                Some(at(3500))
            );
        }
        for elapsed in [3500, 3999] {
            assert_eq!(exchange.deadline(src, &hello, 0, limits, at(elapsed)), None);
        }
        assert_eq!(
            exchange.deadline(src, &hello, 0, limits, at(4000)),
            Some(at(7500))
        );
        hello.supported_codecs.remove(0);
        assert_eq!(
            exchange.deadline(src, &hello, 0, limits, at(4100)),
            Some(at(7600))
        );
        assert_eq!(
            exchange.deadline(src, &hello, 9, limits, at(4200)),
            Some(at(7700))
        );
    }

    #[tokio::test]
    async fn a_four_second_probe_cannot_publish_after_the_reply_cutoff() {
        let start = Instant::now();
        let deadline = Exchange::default()
            .deadline(
                "127.0.0.1:48001".parse().unwrap(),
                &core_protocol::ClientHello::default(),
                0,
                (None, StreamSize::Native),
                start,
            )
            .unwrap();
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let (checked, retired) = oneshot::channel();
        let result = run(deadline, permit, move |current| {
            std::thread::sleep(
                (start + Duration::from_secs(4)).saturating_duration_since(Instant::now()),
            );
            checked.send(current()).unwrap();
        })
        .await;
        assert_eq!(result, Err("encoder preparation deadline"));
        assert!(!retired.await.unwrap());
    }

    #[tokio::test]
    async fn cancellation_retires_a_blocked_probe_without_reusing_its_result() {
        let slots = Arc::new(Semaphore::new(2));
        let (entered, waiting) = oneshot::channel();
        let (release, stalled) = std::sync::mpsc::sync_channel(1);
        let (checked, retired) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(3);
        let task = tokio::spawn(run(
            deadline,
            slots.clone().try_acquire_owned().unwrap(),
            move |current| {
                entered.send(()).unwrap();
                stalled.recv_timeout(Duration::from_secs(3)).unwrap();
                checked.send(current()).unwrap();
            },
        ));
        waiting.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let next = slots.clone().try_acquire_owned().unwrap();
        assert!(slots.clone().try_acquire_owned().is_err());
        assert!(run(deadline, next, |current| current()).await.unwrap());
        release.send(()).unwrap();
        assert!(!retired.await.unwrap());
    }
}
