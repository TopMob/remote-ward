use core_protocol::VideoCodec;
use host_encode::{
    CaptureFrame, EncodeError, Encoder, EncoderFactory, FrameInfo, Output, Pipeline, Settings,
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
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
};

struct Missing(Arc<AtomicUsize>);
impl EncoderFactory for Missing {
    fn open(
        &self,
        _: &ID3D11Device,
        _: (u32, u32),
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
        _: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
        assert_eq!(size, (320, 240));
        let staging_desc = D3D11_TEXTURE2D_DESC {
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
        // SAFETY: Map waits for the copy into staging. Read one BGRA pixel before Unmap.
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
    let mut device = None;
    let mut texture = None;
    let pixels = vec![level; 320 * 240 * 4];
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: 320 * 4,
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
        device
            .CreateTexture2D(&desc(), Some(&init), Some(&mut texture))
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
    pipeline.idle();
    assert_eq!(active.load(Ordering::Acquire), 0);
    assert_eq!(pipeline.dimensions(), Some((320, 240)));
    pipeline.reset();
    assert_eq!(pipeline.dimensions(), None);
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
