use super::*;
use crate::Encoder;
use windows::Win32::Graphics::{
    Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
    Direct3D11::*,
};

const GPU: Adapter = Adapter {
    luid: 7,
    driver: 10,
};
const PROFILE: Profile = Profile {
    capture: Some(GPU),
    wgc: true,
    source: (1920, 1080),
    coded: (1280, 720),
    format: InputFormat::Nv12,
    codec: VideoCodec::H264,
    fps: 60,
    mbps: 10,
};

fn trial(backend: Backend, ms: u64) -> Trial {
    let latency = Duration::from_millis(ms);
    Trial {
        backend,
        target: Target::Gpu(GPU),
        timing: Timing::complete(
            Duration::from_secs(1),
            vec![latency; SAMPLES],
            latency * SAMPLES as u32,
        )
        .unwrap(),
    }
}

#[test]
fn slow_start_and_warmup_are_separate_from_complete_series() {
    let mut count = 0;
    let measured = benchmark::measure(Duration::from_secs(1), |i| {
        count += 1;
        Ok(Duration::from_millis(if i < WARMUP { 200 } else { 6 }))
    })
    .unwrap();
    assert_eq!(count, 150);
    assert_eq!(measured.cold, Duration::from_secs(1));
    assert_eq!(measured.p95, Duration::from_millis(6));
    assert!(Timing::complete(
        Duration::ZERO,
        vec![Duration::ZERO; 119],
        Duration::from_secs(1)
    )
    .is_none());
}

#[test]
fn busy_timeout_device_loss_or_cancellation_abort_the_series() {
    for failure in [
        EncodeError::Busy,
        EncodeError::DeviceLost,
        EncodeError::WorkerStopped,
    ] {
        let mut failure = Some(failure);
        assert!(benchmark::measure(Duration::ZERO, |i| {
            if i == 149 {
                Err(failure.take().unwrap())
            } else {
                Ok(Duration::from_millis(1))
            }
        })
        .is_err());
    }
    assert!(benchmark::measure(Duration::ZERO, |_| Ok(Duration::from_secs(2))).is_err());
    let probe = Probe::default();
    probe.cancel();
    assert!(!probe.publish(choice()));
    assert!(probe.cached.lock().unwrap().is_none());
}

#[test]
fn good_mean_cannot_hide_p95_or_inadequate_throughput() {
    let mut bursty = trial(Backend::Nvenc, 4);
    let mut samples = vec![Duration::from_millis(4); SAMPLES];
    samples[..7].fill(Duration::from_millis(26));
    bursty.timing = Timing::complete(Duration::ZERO, samples, Duration::from_millis(634)).unwrap();
    let mut slow = trial(Backend::Dxgi, 7);
    slow.timing.fps = 52.0;
    let stable = trial(Backend::Hardware, 12);
    let result = select(PROFILE, &[VideoCodec::H264], &[bursty, slow, stable]).unwrap();
    assert_eq!(result.best.backend, Backend::Hardware);
    assert_eq!(result.fallback, Some(Backend::Dxgi));
}

fn choice() -> Choice {
    select(
        PROFILE,
        &[VideoCodec::H264],
        &[trial(Backend::Nvenc, 10), trial(Backend::Hardware, 12)],
    )
    .unwrap()
}

#[test]
fn ties_preserve_order_and_avoid_cross_adapter_copies() {
    let first = trial(Backend::Nvenc, 10);
    let mut second = trial(Backend::Dxgi, 10);
    second.timing.p95 = Duration::from_micros(9900);
    second.timing.fps = 101.0;
    let codecs = [VideoCodec::H264];
    assert_eq!(
        select(PROFILE, &codecs, &[first, second])
            .unwrap()
            .best
            .backend,
        Backend::Nvenc
    );
    second.target = Target::Gpu(Adapter { luid: 8, ..GPU });
    assert_eq!(
        select(PROFILE, &codecs, &[second, first])
            .unwrap()
            .best
            .backend,
        Backend::Nvenc
    );
    assert!(select(PROFILE, &[VideoCodec::HEVC], &[first]).is_none());
    assert!(select(
        Profile {
            format: InputFormat::Bgra,
            ..PROFILE
        },
        &codecs,
        &[first]
    )
    .is_none());
}

#[test]
fn cached_recommendation_requires_current_profile_and_successful_idr_on_same_device() {
    let probe = Probe::default();
    assert!(probe.publish(choice()));
    let hit = |profile| probe.validated(profile, Backend::Nvenc, Target::Gpu(GPU));
    for profile in [
        Profile {
            capture: Some(Adapter { driver: 11, ..GPU }),
            ..PROFILE
        },
        Profile {
            wgc: false,
            ..PROFILE
        },
        Profile {
            fps: 120,
            ..PROFILE
        },
        Profile { mbps: 9, ..PROFILE },
        Profile {
            coded: (960, 540),
            ..PROFILE
        },
        Profile {
            codec: VideoCodec::HEVC,
            ..PROFILE
        },
    ] {
        assert!(hit(profile).is_none());
    }
    assert!(hit(PROFILE).is_some());
    assert!(probe
        .validated(
            PROFILE,
            Backend::Nvenc,
            Target::Gpu(Adapter { luid: 99, ..GPU })
        )
        .is_none());
    assert!(hit(PROFILE).is_none());
    probe.publish(choice());
    probe.reject(Backend::Nvenc, &EncodeError::Busy);
    assert!(hit(PROFILE).is_none());
    probe.publish(choice());
    probe.invalidate();
    assert!(hit(PROFILE).is_none());
    assert!(!probe.publish(choice()));
}

fn test_device(hardware: bool) -> ID3D11Device {
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    let mut device = None;
    // SAFETY: Create a private D3D11 device and protect the context before sharing it.
    unsafe {
        D3D11CreateDevice(
            None,
            if hardware {
                D3D_DRIVER_TYPE_HARDWARE
            } else {
                D3D_DRIVER_TYPE_WARP
            },
            None,
            if hardware {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
            } else {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
            },
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
        let device = device.unwrap();
        let protection = device
            .GetImmediateContext()
            .unwrap()
            .cast::<ID3D11Multithread>()
            .unwrap();
        let _ = protection.SetMultithreadProtected(true);
        device
    }
}

#[derive(Clone, Copy)]
enum Refresh {
    HevcStartupOnly,
    Valid,
    Invalid,
    Timeout,
}
struct Fake(Arc<AtomicBool>, Refresh);
impl Drop for Fake {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl Encoder<ID3D11Texture2D> for Fake {
    fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
        Ok(())
    }
    fn encode(
        &mut self,
        _: &ID3D11Texture2D,
        _: bool,
        _: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        let nal = match self.1 {
            Refresh::HevcStartupOnly => {
                self.1 = Refresh::Timeout;
                bytes.extend_from_slice(&[
                    0, 0, 1, 64, 1, 4, 0, 0, 1, 66, 1, 4, 0, 0, 1, 68, 1, 4, 0, 0, 1, 40, 1, 128,
                ]);
                return Ok((true, 1));
            }
            Refresh::Valid => 5,
            Refresh::Invalid => 1,
            Refresh::Timeout => return Err(EncodeError::Timeout("MFT event")),
        };
        bytes.extend_from_slice(&[0, 0, 1, 7, 1, 0, 0, 1, 8, 2, 0, 0, 1, nal, 3]);
        Ok((true, 1))
    }
}
impl EncoderFactory for Fake {
    fn open(
        &self,
        _: &ID3D11Device,
        _: (u32, u32),
        _: InputFormat,
        _: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
        Ok(Box::new(Self(self.0.clone(), self.1)))
    }
}

#[test]
fn hevc_mft_requires_forced_idr_before_commit() {
    let device = test_device(false);
    let size = (64, 64);
    let texture = crate::processor::probe_frame(&device, size).unwrap();
    let mut slot = Pipeline::new(
        Box::new(Fake(Arc::default(), Refresh::HevcStartupOnly)),
        false,
    );
    slot.factories[0].0 = Backend::Hardware;
    slot.ensure_source(&CaptureFrame {
        texture: &texture,
        device: &device,
        size,
        reusable: false,
    })
    .unwrap();
    let settings = Settings {
        codec: VideoCodec::HEVC,
        fps: 60,
        bitrate_kbps: 4000,
    };
    assert!(matches!(
        slot.prepare(settings),
        Err(EncodeError::Timeout(_))
    ));
    assert_eq!(slot.codec(), None);
    assert!(matches!(
        crate::MftFactory::Software.open(&device, size, InputFormat::Nv12, settings),
        Err(EncodeError::EncoderNotFound(VideoCodec::HEVC))
    ));
}

#[test]
fn first_refresh_timeout_discards_completed_trials_but_auto_can_fall_back() {
    let device = test_device(false);
    let size = (64, 64);
    let texture = crate::processor::probe_frame(&device, size).unwrap();
    let mut slot = Pipeline::new(Box::new(Fake(Arc::default(), Refresh::Valid)), false);
    slot.factories[0].0 = Backend::Software;
    slot.factories.push((
        Backend::Hardware,
        Arc::new(Fake(Arc::default(), Refresh::Timeout)),
    ));
    slot.ensure_source(&CaptureFrame {
        texture: &texture,
        device: &device,
        size,
        reusable: false,
    })
    .unwrap();
    let settings = Settings {
        codec: VideoCodec::H264,
        fps: 60,
        bitrate_kbps: 10_000,
    };
    let mut trials = Vec::new();
    let result = benchmark::compare(&slot, settings, &Probe::default(), |trial| {
        trials.push(trial.backend)
    });
    assert_eq!(trials, [Backend::Software]);
    assert!(matches!(result, Err(EncodeError::Timeout(_))));

    slot.factories.reverse();
    slot.prepare(settings).unwrap();
    assert_eq!(slot.selected.unwrap().0, Backend::Software);
}

#[test]
fn rejected_cached_idr_falls_back_and_cancelled_encoder_drops_before_install() {
    let device = test_device(false);
    let size = (64, 64);
    let texture = crate::processor::probe_frame(&device, size).unwrap();
    let rejected = Arc::new(AtomicBool::new(false));
    let accepted = Arc::new(AtomicBool::new(false));
    let mut slot = Pipeline::new(Box::new(Fake(rejected.clone(), Refresh::Invalid)), false);
    slot.factories[0].0 = Backend::Nvenc;
    slot.factories.push((
        Backend::Software,
        Arc::new(Fake(accepted.clone(), Refresh::Valid)),
    ));
    slot.ensure_source(&CaptureFrame {
        texture: &texture,
        device: &device,
        size,
        reusable: false,
    })
    .unwrap();
    let probe = Arc::new(Probe::default());
    probe.publish(choice());
    slot.probe = Some(probe.clone());
    let settings = Settings {
        codec: VideoCodec::H264,
        fps: 60,
        bitrate_kbps: 10_000,
    };
    let mut cancelled = slot.candidate(StreamSize::Native);
    assert!(cancelled
        .prepare_while(settings, || !rejected.load(Ordering::Acquire))
        .is_err());
    assert!(!slot.install(&mut cancelled));
    assert!(probe.cached.lock().unwrap().is_none());
    assert!(!accepted.load(Ordering::Acquire));
    let mut retry = slot.candidate(StreamSize::Native);
    retry.prepare(settings).unwrap();
    assert_eq!(
        slot.install_after(&mut retry, || Err("reply expired")),
        Err("reply expired")
    );
    assert!(slot.codec().is_none());
    assert_eq!(retry.codec(), Some(settings.codec));
    assert!(slot.install(&mut retry));
    assert_eq!(slot.selected.unwrap().0, Backend::Software);
    slot.idle();
    assert!(accepted.load(Ordering::Acquire));
}

#[test]
#[ignore = "requires a hardware HEVC MFT and D3D11 video processing"]
fn synthetic_hevc_mft_comparison() {
    let device = test_device(true);
    let size = (1920, 1080);
    let texture = crate::processor::probe_frame(&device, size).unwrap();
    let mut base = Pipeline::new(Box::new(crate::MftFactory::Hardware), true);
    base.factories[0].0 = Backend::Hardware;
    base.factories.push((
        Backend::Software,
        Arc::new(Fake(Arc::default(), Refresh::Timeout)),
    ));
    base.ensure_source(&CaptureFrame {
        texture: &texture,
        device: &device,
        size,
        reusable: true,
    })
    .unwrap();
    let settings = Settings {
        codec: VideoCodec::HEVC,
        fps: 60,
        bitrate_kbps: 10_000,
    };
    let choice = benchmark::compare(
        &base.candidate(StreamSize::P720),
        settings,
        &Probe::default(),
        |trial| {
            assert_eq!(trial.backend, Backend::Hardware);
            let capture = Adapter::capture(&device).unwrap();
            assert_eq!(trial.target, Target::Gpu(Adapter::read(&capture).unwrap()));
            eprintln!("{trial:?}");
        },
    )
    .unwrap();
    assert_eq!(choice.best.backend, Backend::Hardware);
}

#[test]
#[ignore = "uses a separate D3D11 hardware device and real encoders, no desktop capture"]
fn synthetic_hardware_comparison() {
    let device = test_device(true);
    let size = (1920, 1080);
    let texture = crate::processor::probe_frame(&device, size).unwrap();
    let mut base = Pipeline::default();
    base.ensure_source(&CaptureFrame {
        texture: &texture,
        device: &device,
        size,
        reusable: true,
    })
    .unwrap();
    for fps in [30, 60, 120] {
        let settings = Settings {
            codec: VideoCodec::H264,
            fps,
            bitrate_kbps: 10_000,
        };
        let probe = Arc::new(Probe::default());
        let choice = benchmark::compare(
            &base.candidate(StreamSize::P720),
            settings,
            &probe,
            |trial| {
                eprintln!("{fps} FPS {trial:?}");
            },
        )
        .unwrap();
        assert!(probe.publish(choice));
        base.probe = Some(probe);
        for attempt in 1..=2 {
            let mut session = base.candidate(StreamSize::P720);
            let start = Instant::now();
            session.prepare(settings).unwrap();
            eprintln!(
                "Auto #{attempt} {:?} {:?}",
                session.selected,
                start.elapsed()
            );
            assert!(base.install(&mut session));
            base.idle();
        }
        base.probe = None;
    }
}
