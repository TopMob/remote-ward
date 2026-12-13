//! Local-only codec measurements. No image data is saved or transmitted.
use client_app::MftVideoDecoder;
use core_protocol::VideoCodec;
use host_capture::{CaptureBackend, ScreenCaptureSession};
use host_encode::{CaptureFrame, EncodeError, FrameInfo, Output, Pipeline, Settings};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

fn percentiles(samples: &mut [u64]) -> [u64; 3] {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    [50, 95, 99].map(|p| samples[(samples.len() * p).div_ceil(100) - 1])
}

#[test]
fn nearest_rank() {
    assert_eq!(percentiles(&mut [3, 1, 2]), [2, 3, 3]);
    assert_eq!(
        percentiles(&mut (1..=100).rev().collect::<Vec<_>>()),
        [50, 95, 99]
    );
}

fn baseline(backend: CaptureBackend, codec: VideoCodec) {
    let (tx, rx) = mpsc::sync_channel(4);
    let overflow = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let enabled = ready.clone();
    let full = overflow.clone();
    let state = Mutex::new(Pipeline::default());
    let threaded = backend == CaptureBackend::Wgc
        && std::env::var("REMOTE_WARD_ENCODE_WORKER").as_deref() == Ok("1");
    let skips = Arc::new(AtomicU64::new(0));
    let skipped = skips.clone();
    let clock = Instant::now();
    let result_tx = tx.clone();
    let output: Output = Arc::new(move |unit| {
        let elapsed = (clock.elapsed().as_micros() as u64).saturating_sub(unit.timestamp_us);
        match result_tx.try_send(Ok((unit.bytes.to_vec(), unit.encode_us, elapsed))) {
            Ok(()) => true,
            Err(_) => {
                full.store(true, Ordering::Relaxed);
                false
            }
        }
    });
    let callback =
        move |texture: *mut std::ffi::c_void, device: *mut std::ffi::c_void, w: u32, h: u32| {
            if !enabled.load(Ordering::Acquire) {
                return Ok(());
            }
            let info = FrameInfo {
                session_id: 1,
                refresh: false,
                timestamp_us: clock.elapsed().as_micros() as u64,
                settings: Settings {
                    fps: 60,
                    bitrate_kbps: 20000,
                    codec,
                },
            };
            // SAFETY: Capture lends both interfaces until this callback returns.
            let frame = unsafe {
                CaptureFrame::borrow(&texture, &device, (w, h), backend == CaptureBackend::Wgc)?
            };
            let mut pipeline = state.lock().unwrap();
            let failure = match pipeline.submit(&frame, info, &output) {
                Err(EncodeError::Busy) => {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Err(error) => Some(error.to_string()),
                Ok(()) if pipeline.uses_worker() != threaded => {
                    Some("requested worker path unavailable".into())
                }
                Ok(()) => None,
            };
            if let Some(reason) = failure {
                let _ = tx.try_send(Err(reason));
            }
            Ok(())
        };
    let mut capture = match backend {
        CaptureBackend::Wgc => ScreenCaptureSession::start(callback),
        CaptureBackend::Dxgi => ScreenCaptureSession::start_dxgi_monitor(0, callback),
    }
    .expect("capture failed");
    let (w, h) = (capture.width, capture.height);
    let actual = capture.backend;
    let consumer = std::thread::spawn(move || {
        assert_eq!(actual, backend, "capture fell back to another backend");
        let mut decoder = MftVideoDecoder::new(w, h, codec).expect("decoder unavailable");
        decoder.set_fps(60);
        let mut buffer = Vec::new();
        let mut encode = Vec::new();
        let mut capture_to_unit = Vec::new();
        let mut decode = Vec::new();
        let start = Instant::now();
        ready.store(true, Ordering::Release);
        while start.elapsed() < Duration::from_secs(70) {
            assert!(!overflow.load(Ordering::Relaxed), "decoder queue overflow");
            let (bytes, us, total_us) = rx
                .recv_timeout(Duration::from_secs(3))
                .expect("keep the desktop moving")
                .expect("encode failed");
            let measuring = start.elapsed() >= Duration::from_secs(10);
            if measuring {
                encode.push(us);
                capture_to_unit.push(total_us);
            }
            if let Some((dw, dh, latency)) = decoder.decode_into(&bytes, &mut buffer).unwrap() {
                assert_eq!((dw, dh), (w, h));
                assert_eq!(buffer.len(), w as usize * h as usize * 3 / 2);
                if measuring {
                    decode.push(latency);
                }
            }
        }
        assert!(!overflow.load(Ordering::Relaxed), "decoder queue overflow");
        assert!(
            decode.len() >= 60 && decode.len() + 4 >= encode.len(),
            "insufficient decoded output"
        );
        println!("{backend:?} {codec:?} worker={threaded} {w}x{h} @60 20000kbps n={} busy_including_warmup={} p50/p95/p99 encode_us={:?} capture_to_unit_us={:?} decode_cpu_output_us={:?}",
            decode.len(),skips.load(Ordering::Relaxed),percentiles(&mut encode),percentiles(&mut capture_to_unit),percentiles(&mut decode));
    });
    let result = consumer.join();
    capture.stop();
    result.unwrap();
}

macro_rules! route {
    ($name:ident,$backend:ident,$codec:ident) => {
        #[test]
        #[ignore = "requires NVIDIA display, moving desktop and matching MFT"]
        fn $name() {
            baseline(CaptureBackend::$backend, VideoCodec::$codec);
        }
    };
}
route!(wgc_avc, Wgc, H264);
route!(wgc_hevc, Wgc, HEVC);
route!(dxgi_avc, Dxgi, H264);
route!(dxgi_hevc, Dxgi, HEVC);
