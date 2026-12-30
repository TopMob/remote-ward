use core_protocol::VideoCodec;
use host_encode::{
    CaptureFrame, EncodeError, Encoder, EncoderFactory, FrameInfo, InputFormat, Output, Pipeline,
    Settings,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc,
};
use std::time::Duration;
use windows::core::Interface;
use windows::Win32::Graphics::{
    Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
    Direct3D11::*,
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
};

struct Missing(Arc<AtomicUsize>);
impl EncoderFactory for Missing {
    fn open(
        &self,
        _: &ID3D11Device,
        _: (u32, u32),
        _: InputFormat,
        settings: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(EncodeError::EncoderNotFound(settings.codec))
    }
}

struct ReadbackFactory(Arc<AtomicUsize>);
struct Readback {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    active: Arc<AtomicUsize>,
}

fn desc() -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: 320,
        Height: 240,
        MipLevels: 1,
        ArraySize: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ..Default::default()
    }
}

impl EncoderFactory for ReadbackFactory {
    fn open(
        &self,
        device: &ID3D11Device,
        size: (u32, u32),
        format: InputFormat,
        _: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
        let format = match format {
            InputFormat::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            InputFormat::Nv12 => DXGI_FORMAT_NV12,
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            Format: format,
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc()
        };
        let mut staging = None;
        // SAFETY: Same dimensions as the input and read-only CPU mapping.
        unsafe {
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        }
        let context = unsafe { device.GetImmediateContext()? };
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(Readback {
            context,
            staging: staging.unwrap(),
            active: self.0.clone(),
        }))
    }
}
impl Drop for Readback {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Encoder<ID3D11Texture2D> for Readback {
    fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
        Ok(())
    }
    fn encode(
        &mut self,
        input: &ID3D11Texture2D,
        refresh: bool,
        reusable: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Map waits for the copy into staging. Read four bytes before Unmap.
        unsafe {
            self.context.CopyResource(&self.staging, input);
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pixel = std::ptr::read_unaligned(mapped.pData.cast::<[u8; 4]>());
            self.context.Unmap(&self.staging, 0);
            bytes.extend_from_slice(&pixel);
        }
        bytes.push(u8::from(reusable));
        bytes.extend_from_slice(&(input.as_raw() as usize).to_le_bytes());
        Ok((refresh, 0))
    }
}

fn source(level: u8) -> (ID3D11Device, ID3D11Texture2D) {
    sized_source(level, 320, 240)
}

fn sized_source(level: u8, w: u32, h: u32) -> (ID3D11Device, ID3D11Texture2D) {
    source_with_bind_flags(level, w, h, 0)
}

fn source_with_bind_flags(
    level: u8,
    w: u32,
    h: u32,
    flags: u32,
) -> (ID3D11Device, ID3D11Texture2D) {
    let mut device = None;
    let mut texture = None;
    let pixels = vec![level; (w * h * 4) as usize];
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: w * 4,
        ..Default::default()
    };
    // SAFETY: One tightly packed initialized subresource on the selected hardware device.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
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
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    BindFlags: flags,
                    ..desc()
                },
                Some(&init),
                Some(&mut texture),
            )
            .unwrap();
        (device, texture.unwrap())
    }
}

#[test]
#[ignore = "requires D3D11 hardware"]
fn copied_pixels_survive_device_changes_and_direct_input_is_preserved() {
    let active = Arc::new(AtomicUsize::new(0));
    let missing = Arc::new(AtomicUsize::new(0));
    let mut pipeline = Pipeline::new(Box::new(Missing(missing.clone())), true);
    pipeline.add_fallback(Box::new(ReadbackFactory(active.clone())));
    let (tx, rx) = mpsc::sync_channel(1);
    let output: Output = Arc::new(move |u| tx.send((u.keyframe, u.bytes.to_vec())).is_ok());
    let info = FrameInfo {
        session_id: 1,
        refresh: false,
        timestamp_us: 0,
        settings: Settings {
            fps: 60,
            bitrate_kbps: 20000,
            codec: VideoCodec::H264,
        },
    };
    for (level, reusable) in [(23, true), (96, true), (183, false)] {
        let (device, texture) = source(level);
        let frame = CaptureFrame {
            texture: &texture,
            device: &device,
            size: (320, 240),
            reusable,
        };
        assert!(pipeline.bind(&frame).unwrap());
        assert_eq!(active.load(Ordering::Acquire), 0);
        for first in [true, false] {
            pipeline.submit(&frame, info, &output).unwrap();
            let (keyframe, bytes) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(keyframe, first);
            assert_eq!(&bytes[..4], &[level; 4]);
            assert_eq!(bytes[4], u8::from(reusable));
            let handle = usize::from_le_bytes(bytes[5..].try_into().unwrap());
            assert_eq!(handle != texture.as_raw() as usize, reusable);
        }
        assert_eq!(active.load(Ordering::Acquire), 1);
    }
    assert_eq!(missing.load(Ordering::Relaxed), 3);
    let retired = pipeline.idle_take().expect("active encoder taken");
    assert_eq!(pipeline.codec(), None);
    assert_eq!(pipeline.dimensions(), Some((320, 240)));
    assert_eq!(active.load(Ordering::Acquire), 1);
    drop(retired);
    assert_eq!(active.load(Ordering::Acquire), 0);
    pipeline.reset();
    assert_eq!(pipeline.dimensions(), None);
}

#[test]
#[ignore = "requires D3D11 hardware"]
fn dxgi_mft_rejects_unprotected_hardware_context() {
    use host_encode::MftFactory;
    let mut device = None;
    // SAFETY: Creates an isolated hardware D3D11 device without enabling multithread protection.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
    }
    let device = device.unwrap();
    let settings = Settings {
        codec: VideoCodec::H264,
        fps: 60,
        bitrate_kbps: 10_000,
    };
    assert!(matches!(
        MftFactory::Dxgi.open(&device, (320, 240), InputFormat::Nv12, settings),
        Err(EncodeError::Unsupported(_))
    ));
}

#[test]
#[ignore = "requires D3D11 hardware"]
fn low_rate_admission_precedes_worker_copies() {
    let (device, texture) = source(73);
    let frame = CaptureFrame {
        texture: &texture,
        device: &device,
        size: (320, 240),
        reusable: true,
    };
    let mut pipeline = Pipeline::new(Box::new(ReadbackFactory(Default::default())), true);
    let settings = Settings {
        codec: VideoCodec::H264,
        bitrate_kbps: 2000,
        fps: 15,
    };
    pipeline.bind(&frame).unwrap();
    pipeline.prepare(settings).unwrap();
    assert!(pipeline.uses_worker());
    let (tx, rx) = mpsc::sync_channel(1);
    let output: Output =
        Arc::new(move |u| tx.send((u.timestamp_us, u.keyframe, u.bytes[0])).is_ok());
    let mut refresh = false;
    let mut delivered = 0;
    for i in 0..60 {
        let timestamp_us = i * 1_000_000 / 60;
        refresh |= i == 1;
        if !pipeline.admit(1, settings.fps, timestamp_us) {
            continue;
        }
        assert_eq!(i % 4, 0);
        let info = FrameInfo {
            session_id: 1,
            timestamp_us,
            settings,
            refresh,
        };
        pipeline.submit(&frame, info, &output).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (timestamp_us, i == 0 || i == 4, 73)
        );
        refresh = false;
        delivered += 1;
    }
    assert_eq!(delivered, 15);
}

#[test]
#[ignore = "requires D3D11 video processing"]
fn scaled_pipeline_reuses_output_and_discards_probe() {
    use core_protocol::StreamSize;
    let active = Arc::new(AtomicUsize::new(0));
    let mut pipeline = Pipeline::new(Box::new(ReadbackFactory(active.clone())), true);
    let (device, texture) = sized_source(255, 1920, 1080);
    let (tx, rx) = mpsc::channel();
    let output: Output = Arc::new(move |u| tx.send((u.keyframe, u.bytes.to_vec())).is_ok());
    for (limit, fps, reusable) in [
        (StreamSize::P540, 15, true),
        (StreamSize::P720, 30, false),
        (StreamSize::Native, 60, false),
    ] {
        let frame = CaptureFrame {
            texture: &texture,
            device: &device,
            size: (1920, 1080),
            reusable,
        };
        pipeline.bind(&frame).unwrap();
        pipeline.set_limit(limit);
        let settings = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 2000,
            fps,
        };
        pipeline.prepare(settings).unwrap();
        assert_eq!(pipeline.dimensions(), Some(frame.size));
        assert_eq!(active.load(Ordering::Acquire), 1);
        assert!(rx.try_recv().is_err());
        assert_eq!(pipeline.uses_worker(), reusable);
        let mut handles = std::collections::HashSet::new();
        for i in 0..4 {
            pipeline
                .submit(
                    &frame,
                    FrameInfo {
                        session_id: 1,
                        refresh: false,
                        timestamp_us: i * 1_000_000 / fps as u64,
                        settings,
                    },
                    &output,
                )
                .unwrap();
            let (keyframe, bytes) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(keyframe, i == 0);
            let scaled = limit != StreamSize::Native;
            let white = if scaled { 235u8 } else { 255 };
            assert!(bytes[..4].iter().all(|v| v.abs_diff(white) <= 2));
            assert_eq!(bytes[4], u8::from(scaled));
            let handle = usize::from_le_bytes(bytes[5..].try_into().unwrap());
            assert_eq!(handle != texture.as_raw() as usize, scaled);
            handles.insert(handle);
        }
        assert_eq!(handles.len(), if reusable { 2 } else { 1 });
    }
}

#[test]
#[ignore = "requires D3D11 video processing"]
fn shader_only_capture_converts_live_and_retained_frames() {
    let (device, texture) =
        source_with_bind_flags(255, 1280, 720, D3D11_BIND_SHADER_RESOURCE.0 as u32);
    for reusable in [true, false] {
        let active = Arc::new(AtomicUsize::new(0));
        let mut pipeline = Pipeline::new(Box::new(ReadbackFactory(active.clone())), true);
        pipeline.set_limit(core_protocol::StreamSize::P540);
        let frame = CaptureFrame {
            texture: &texture,
            device: &device,
            size: (1280, 720),
            reusable,
        };
        let (tx, rx) = mpsc::channel();
        let output: Output = Arc::new(move |u| tx.send(u.bytes[0]).is_ok());
        let info = FrameInfo {
            session_id: 1,
            refresh: true,
            timestamp_us: 0,
            settings: Settings {
                codec: VideoCodec::H264,
                bitrate_kbps: 2000,
                fps: 60,
            },
        };
        pipeline.submit(&frame, info, &output).unwrap();
        assert_eq!(pipeline.uses_worker(), reusable);
        assert!(
            rx.recv_timeout(Duration::from_secs(2))
                .unwrap()
                .abs_diff(235)
                <= 2
        );
        pipeline
            .resubmit_last(
                FrameInfo {
                    timestamp_us: 20000,
                    ..info
                },
                &output,
            )
            .unwrap();
        assert!(
            rx.recv_timeout(Duration::from_secs(2))
                .unwrap()
                .abs_diff(235)
                <= 2
        );
        assert_eq!(active.load(Ordering::Acquire), 1);
    }
}

#[test]
#[ignore = "requires hardware HEVC MFT and D3D11 video processing"]
fn hevc_scaled_refresh_survives_source_release_and_rejects_stale_device() {
    use core_protocol::StreamSize;
    use host_encode::MftFactory;
    let mut pipeline = Pipeline::new(Box::new(MftFactory::Hardware), true);
    let (tx, rx) = mpsc::sync_channel(1);
    let output: Output = Arc::new(move |u| tx.try_send((u.keyframe, u.generation.clone())).is_ok());
    let info = FrameInfo {
        session_id: 1,
        refresh: true,
        timestamp_us: 0,
        settings: Settings {
            codec: VideoCodec::HEVC,
            fps: 60,
            bitrate_kbps: 8000,
        },
    };
    let timeout = Duration::from_secs(3);
    for (limit, reusable) in [(StreamSize::P720, true), (StreamSize::P540, false)] {
        pipeline.set_limit(limit);
        let (device, texture) = sized_source(128, 1920, 1080);
        let frame = CaptureFrame {
            texture: &texture,
            device: &device,
            size: (1920, 1080),
            reusable,
        };
        pipeline.submit(&frame, info, &output).unwrap();
        drop(texture);
        let (key, generation) = rx.recv_timeout(timeout).unwrap();
        assert!(key && generation.is_active());
        pipeline.resubmit_last(info, &output).unwrap();
        assert!(rx.recv_timeout(timeout).unwrap().0);
        let (_other, foreign) = sized_source(128, 1920, 1080);
        let stale = CaptureFrame {
            texture: &foreign,
            device: &device,
            size: (1920, 1080),
            reusable,
        };
        assert!(matches!(
            pipeline.submit(&stale, info, &output),
            Err(EncodeError::DeviceLost)
        ));
        assert!(!generation.is_active());
        assert!(!pipeline.has_last_frame());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
#[ignore = "requires NVIDIA hardware with NVENC and D3D11 video processing"]
fn nvenc_scaled_h264_refresh() {
    let (device, texture) = sized_source(255, 1920, 1080);
    let frame = CaptureFrame {
        texture: &texture,
        device: &device,
        size: (1920, 1080),
        reusable: true,
    };
    let mut pipeline = Pipeline::default();
    let (tx, rx) = mpsc::channel();
    let output: Output = Arc::new(move |u| tx.send((u.keyframe, u.bytes.len())).is_ok());
    for (limit, fps) in [
        (core_protocol::StreamSize::Native, 60),
        (core_protocol::StreamSize::P540, 15),
        (core_protocol::StreamSize::P720, 30),
    ] {
        pipeline.set_limit(limit);
        let settings = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 2000,
            fps,
        };
        pipeline
            .submit(
                &frame,
                FrameInfo {
                    session_id: 1,
                    refresh: false,
                    timestamp_us: 0,
                    settings,
                },
                &output,
            )
            .unwrap();
        let (refresh, bytes) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(refresh && bytes > 0);
    }
}

#[test]
#[ignore = "requires NVIDIA hardware with NVENC and D3D11 video processing"]
fn nvenc_static_desktop_startup_and_repeated_refresh() {
    let (device, texture) = sized_source(255, 2560, 1440);
    let frame = CaptureFrame {
        texture: &texture,
        device: &device,
        size: (2560, 1440),
        reusable: true,
    };
    let mut pipeline = Pipeline::default();
    pipeline.bind(&frame).unwrap();
    let (tx, rx) = mpsc::channel();
    let output: Output =
        Arc::new(move |u| tx.send((u.timestamp_us, u.keyframe, u.bytes.len())).is_ok());
    let settings = Settings {
        codec: VideoCodec::H264,
        bitrate_kbps: 44_743,
        fps: 60,
    };
    for limit in [
        core_protocol::StreamSize::Native,
        core_protocol::StreamSize::P720,
    ] {
        pipeline.set_limit(limit);
        for i in 0..20 {
            let info = FrameInfo {
                session_id: 1,
                timestamp_us: i * 100_000,
                refresh: true,
                settings,
            };
            pipeline.resubmit_last(info, &output).unwrap();
            let (timestamp, refresh, bytes) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(timestamp, info.timestamp_us);
            assert!(refresh && bytes > 0);
        }
    }
}

struct IncompleteRefresh(bool);

impl EncoderFactory for IncompleteRefresh {
    fn open(
        &self,
        _: &ID3D11Device,
        _: (u32, u32),
        _: InputFormat,
        _: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
        Ok(Box::new(Self(self.0)))
    }
}

impl Encoder<ID3D11Texture2D> for IncompleteRefresh {
    fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
        unreachable!()
    }
    fn encode(
        &mut self,
        _: &ID3D11Texture2D,
        refresh: bool,
        reusable: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        assert!(refresh && !reusable);
        if !self.0 {
            bytes.push(1);
        }
        Ok((self.0, 0))
    }
}

#[test]
#[ignore = "requires D3D11 hardware"]
fn native_preflight_rejects_empty_or_non_refresh_output_before_fallback() {
    let (device, texture) = source(77);
    let frame = CaptureFrame {
        texture: &texture,
        device: &device,
        size: (320, 240),
        reusable: false,
    };
    let settings = Settings {
        fps: 60,
        bitrate_kbps: 5000,
        codec: VideoCodec::H264,
    };
    for empty in [true, false] {
        let mut pipeline = Pipeline::new(Box::new(IncompleteRefresh(empty)), false);
        pipeline.bind(&frame).unwrap();
        assert!(matches!(
            pipeline.prepare(settings),
            Err(EncodeError::Unsupported(_))
        ));
        assert_eq!(pipeline.codec(), None);
    }
    let active = Arc::new(AtomicUsize::new(0));
    let mut pipeline = Pipeline::new(Box::new(IncompleteRefresh(true)), false);
    pipeline.add_fallback(Box::new(ReadbackFactory(active.clone())));
    pipeline.bind(&frame).unwrap();
    pipeline.prepare(settings).unwrap();
    assert_eq!(active.load(Ordering::Acquire), 1);
    let output: Output = Arc::new(|unit| {
        assert!(unit.keyframe);
        assert_eq!(&unit.bytes[..4], &[77; 4]);
        true
    });
    pipeline
        .submit(
            &frame,
            FrameInfo {
                session_id: 1,
                refresh: false,
                timestamp_us: 0,
                settings,
            },
            &output,
        )
        .unwrap();
}

#[test]
#[ignore = "requires D3D11 timestamp queries"]
fn idle_snapshot_profile() {
    use std::time::Instant;
    let (device, texture) = sized_source(120, 1920, 1080);
    let frame = CaptureFrame {
        device: &device,
        texture: &texture,
        size: (1920, 1080),
        reusable: false,
    };
    let mut pipe = Pipeline::new(Box::new(ReadbackFactory(Arc::default())), false);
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
    let output: Output = Arc::new(|unit| {
        assert_eq!(unit.bytes[0], 120);
        true
    });
    // SAFETY: Queries are issued and read on the same single-threaded immediate context.
    unsafe {
        let ctx = device.GetImmediateContext().unwrap();
        let query = |kind| {
            let mut query = None;
            device
                .CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: kind,
                        MiscFlags: 0,
                    },
                    Some(&mut query),
                )
                .unwrap();
            query.unwrap()
        };
        let disjoint = query(D3D11_QUERY_TIMESTAMP_DISJOINT);
        let begin = query(D3D11_QUERY_TIMESTAMP);
        let end = query(D3D11_QUERY_TIMESTAMP);
        for fps in [60, 15] {
            let mut times = vec![];
            let mut gpu = vec![];
            for _ in 0..24 {
                pipe.reset();
                ctx.Begin(&disjoint);
                ctx.End(&begin);
                for _ in 0..fps {
                    pipe.ensure_source(&frame).unwrap();
                    pipe.retain(&frame);
                }
                ctx.End(&end);
                ctx.End(&disjoint);
                let start = Instant::now();
                pipe.resubmit_last(info, &output).unwrap();
                times.push(start.elapsed().as_micros());
                let freq: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT = read_query(&ctx, &disjoint);
                if !freq.Disjoint.as_bool() {
                    let a: u64 = read_query(&ctx, &begin);
                    let b: u64 = read_query(&ctx, &end);
                    gpu.push((b - a) * 1_000_000 / freq.Frequency);
                }
            }
            gpu.sort();
            times.sort();
            println!(
                "idle_fps={fps} gpu_batch_median_us={} first_readback_p50_p95_p99_us={:?}",
                gpu[gpu.len() / 2],
                [times[11], times[22], times[23]]
            );
        }
    }
}

/// # Safety
/// T must be the exact payload type of the completed D3D11 query.
unsafe fn read_query<T: Default>(ctx: &ID3D11DeviceContext, query: &ID3D11Query) -> T {
    let mut value = T::default();
    assert_eq!(
        unsafe { query.GetDataSize() } as usize,
        std::mem::size_of::<T>()
    );
    let limit = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: T matches the query payload. The raw HRESULT distinguishes S_FALSE from completion.
        let hr = unsafe {
            (ctx.vtable().GetData)(
                ctx.as_raw(),
                query.as_raw(),
                std::ptr::addr_of_mut!(value).cast(),
                std::mem::size_of::<T>() as u32,
                0,
            )
        };
        hr.ok().unwrap();
        if hr.0 == 0 {
            return value;
        }
        assert!(std::time::Instant::now() < limit);
        std::thread::yield_now();
    }
}
