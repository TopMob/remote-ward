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
    host_server::init_dpi();
    let (tx, rx) = mpsc::sync_channel(4);
    let overflow = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let enabled = ready.clone();
    let full = overflow.clone();
    let pipeline = Pipeline::default();
    let threaded = backend == CaptureBackend::Wgc && pipeline.is_threaded();
    let state = Mutex::new(pipeline);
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
        #[ignore = "requires a moving Windows desktop and matching video codecs"]
        fn $name() {
            baseline(CaptureBackend::$backend, VideoCodec::$codec);
        }
    };
}
route!(wgc_avc, Wgc, H264);
route!(wgc_hevc, Wgc, HEVC);
route!(dxgi_avc, Dxgi, H264);
route!(dxgi_hevc, Dxgi, HEVC);

fn process_cpu_us() -> u64 {
    use windows::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: All four output arguments point to separate writable FILETIME values.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut kernel,
            &mut user,
        )
        .unwrap();
    }
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    (ticks(kernel) + ticks(user)) / 10
}

#[test]
#[ignore = "requires Intel or other D3D11-aware hardware H.264 MFT"]
fn profile_mft_surfaces() {
    use host_encode::{EncoderFactory, InputFormat, MftFactory};
    use windows::{
        core::Interface,
        Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::Common::*,
        },
    };
    let _ = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .try_init();
    let (w, h) = (1920u32, 1080u32);
    let settings = Settings {
        codec: VideoCodec::H264,
        bitrate_kbps: 8000,
        fps: 60,
    };
    let mut pixels = vec![96u8; (w * h * 3 / 2) as usize];
    for uv in pixels[(w * h) as usize..].chunks_exact_mut(2) {
        uv.copy_from_slice(&[80, 180]);
    }
    for mode in [MftFactory::Hardware, MftFactory::Dxgi] {
        for cycle in 0..2 {
            let startup = Instant::now();
            let mut device = None;
            let mut texture = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_NV12,
                ArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: w,
                ..Default::default()
            };
            // SAFETY: Both NV12 planes are fully initialized with matching pitch and size.
            let device = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
                .unwrap();
                let device = device.unwrap();
                let _ = device
                    .GetImmediateContext()
                    .unwrap()
                    .cast::<ID3D11Multithread>()
                    .unwrap()
                    .SetMultithreadProtected(true);
                device
                    .CreateTexture2D(&desc, Some(&init), Some(&mut texture))
                    .unwrap();
                device
            };
            let texture = texture.unwrap();
            let mut encoder = mode
                .open(&device, (w, h), InputFormat::Nv12, settings)
                .unwrap();
            let mut bytes = vec![];
            let mut times = vec![];
            let mut units = vec![];
            let mut first = 0;
            let mut cpu = 0;
            for i in 0..120 {
                let refresh = i % 30 == 0;
                let (idr, us) = encoder
                    .encode(&texture, refresh, true, &mut bytes)
                    .unwrap_or_else(|e| panic!("{mode:?} cycle={cycle} frame={i} {e:?}"));
                assert!(!refresh || idr);
                if i == 0 {
                    first = startup.elapsed().as_millis();
                }
                if i < 6 {
                    units.push(bytes.clone());
                }
                if i == 59 {
                    cpu = process_cpu_us();
                }
                if i >= 60 {
                    times.push(us);
                }
            }
            println!(
                "{mode:?} cycle={cycle} first_ms={first} cpu_us={} encode_us={:?}",
                process_cpu_us() - cpu,
                percentiles(&mut times)
            );
            drop(encoder);
            let mut decoder = MftVideoDecoder::new(w, h, VideoCodec::H264).unwrap();
            let frame = units
                .iter()
                .find_map(|data| decoder.decode(data).unwrap())
                .unwrap();
            assert_eq!((frame.width, frame.height), (w, h));
            let uv = (w * h) as usize;
            for (index, want) in [(0, 96), (uv, 80), (uv + 1, 180)] {
                assert!(
                    frame.data[index].abs_diff(want) <= 6,
                    "channel {index}: {}",
                    frame.data[index]
                );
            }
        }
    }
}

#[test]
#[ignore = "uses D3D11 and a hidden local swap chain"]
fn idle_to_first_present() {
    use windows::{
        core::{w, Interface},
        Win32::{
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
                Direct3D11::*,
                Dxgi::Common::*,
            },
            UI::WindowsAndMessaging::*,
        },
    };
    let (w, h) = (1920u32, 1080u32);
    let mut device = None;
    let mut texture = None;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let pixels = vec![200u8; (w * h * 4) as usize];
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: w * 4,
        ..Default::default()
    };
    // SAFETY: This test creates its own hidden window and fully initialized BGRA surface.
    let (hwnd, device) = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
        let device = device.unwrap();
        let _ = device
            .GetImmediateContext()
            .unwrap()
            .cast::<ID3D11Multithread>()
            .unwrap()
            .SetMultithreadProtected(true);
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut texture))
            .unwrap();
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            w as i32,
            h as i32,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        (hwnd, device)
    };
    let texture = texture.unwrap();
    let frame = CaptureFrame {
        texture: &texture,
        device: &device,
        size: (w, h),
        reusable: false,
    };
    let mut renderer = client_app::D3D11Renderer::new(hwnd, w, h).unwrap();
    let mut timings = [Vec::new(), Vec::new()];
    let mut cpu = [0u64; 2];
    let (tx, rx) = mpsc::sync_channel(1);
    let output: Output = Arc::new(move |u| tx.try_send(u.bytes.to_vec()).is_ok());
    let info = FrameInfo {
        session_id: 1,
        refresh: true,
        timestamp_us: 0,
        settings: Settings {
            fps: 60,
            codec: VideoCodec::H264,
            bitrate_kbps: 8000,
        },
    };
    for run in 0..8 {
        for idx in [run % 2, 1 - run % 2] {
            let fps = [60, 15][idx];
            let mut pipe = Pipeline::default();
            let start = Instant::now();
            let before = process_cpu_us();
            for n in 0..fps {
                if idx == 0 {
                    pipe.bind(&frame).unwrap();
                } else {
                    pipe.ensure_source(&frame).unwrap();
                }
                pipe.retain(&frame);
                std::thread::sleep(
                    (Duration::from_secs(1) * (n + 1) / fps).saturating_sub(start.elapsed()),
                );
            }
            cpu[idx] += process_cpu_us() - before;
            let start = Instant::now();
            let mut decoder = MftVideoDecoder::new(w, h, VideoCodec::H264).unwrap();
            let image = (0..4)
                .find_map(|_| {
                    pipe.resubmit_last(info, &output).unwrap();
                    decoder
                        .decode(&rx.recv_timeout(Duration::from_secs(2)).unwrap())
                        .unwrap()
                })
                .unwrap();
            assert!(image.data[0] > 150);
            assert!(renderer
                .draw_nv12(&image.data, image.width, image.height)
                .unwrap());
            assert!(renderer.present().unwrap());
            timings[idx].push(start.elapsed().as_micros() as u64);
        }
    }
    drop(renderer);
    // SAFETY: The creating thread owns this HWND and has released the swap chain.
    unsafe {
        DestroyWindow(hwnd).unwrap();
    }
    for (idx, rate) in [60, 15].into_iter().enumerate() {
        println!(
            "idle_fps={rate} idle_cpu_us={} first_present_us={:?}",
            cpu[idx],
            percentiles(&mut timings[idx])
        );
    }
}
