use super::*;
use host_encode::{EncoderFactory, InputFormat, MftFactory, Settings};
use windows::Win32::{
    Graphics::{Direct3D11::*, Dxgi::Common::*},
    Media::MediaFoundation::{MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_END_OF_STREAM},
};

fn verify_idr(data: &[u8], w: u32, h: u32) {
    let mut decoder = MftVideoDecoder::new(w, h, VideoCodec::HEVC).unwrap();
    let mut pixels = Vec::new();
    let mut frame = decoder.decode_internal(data, &mut pixels, false).unwrap();
    if frame.is_none() {
        // SAFETY: Signal the end of this one-sample stream on the decoder's owning thread.
        unsafe {
            decoder
                .decoder()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .unwrap();
            decoder
                .decoder()
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .unwrap();
        }
        frame = decoder
            .pull_output_internal(Instant::now(), &mut pixels, false)
            .unwrap();
    }
    let Some(DecodedFrameOutput::Cpu { width, height, .. }) = frame else {
        panic!("no frame from a single HEVC IDR");
    };
    assert_eq!((width, height), (w, h));
    let uv = (w * h) as usize;
    for (offset, expected) in [(0, 96), (uv, 80), (uv + 1, 180)] {
        assert!(
            pixels[offset].abs_diff(expected) <= 6,
            "channel {offset}: {}",
            pixels[offset]
        );
    }
}

fn check(mode: MftFactory) {
    let _ = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .try_init();
    let device = create_video_d3d11_device().unwrap();
    let settings = Settings {
        codec: VideoCodec::HEVC,
        fps: 60,
        bitrate_kbps: 8000,
    };
    for (w, h) in [(1920u32, 1080u32), (1280, 720), (960, 540), (1920, 1080)] {
        let mut pixels = vec![96u8; (w * h * 3 / 2) as usize];
        for uv in pixels[(w * h) as usize..].chunks_exact_mut(2) {
            uv.copy_from_slice(&[80, 180]);
        }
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
        let mut texture = None;
        // SAFETY: Both NV12 planes are initialized and kept alive through texture creation.
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut texture))
                .unwrap()
        };
        let texture = texture.unwrap();
        let startup = Instant::now();
        let mut encoder = mode
            .open(&device, (w, h), InputFormat::Nv12, settings)
            .unwrap();
        assert!(encoder
            .reconfigure(Settings {
                codec: VideoCodec::H264,
                ..settings
            })
            .is_err());
        let mut bytes = vec![];
        let mut times = vec![];
        let mut idrs = vec![];
        let mut first_ms = 0;
        for i in 0..120 {
            let refresh = i % 30 == 0;
            let (key, us) = encoder.encode(&texture, refresh, true, &mut bytes).unwrap();
            if i == 0 {
                first_ms = startup.elapsed().as_millis();
            }
            if refresh {
                assert!(key);
                idrs.push(bytes.clone());
            }
            if i >= 60 {
                times.push(us);
            }
        }
        assert!(encoder.adapter_luid().is_some());
        times.sort_unstable();
        println!("{mode:?} {w}x{h} first_ms={first_ms} p95_us={}", times[56]);
        for (fps, bitrate_kbps) in [(60, 4000), (30, 4000), (60, 8000)] {
            encoder
                .reconfigure(Settings {
                    fps,
                    bitrate_kbps,
                    ..settings
                })
                .unwrap();
            let (key, _) = encoder.encode(&texture, true, true, &mut bytes).unwrap();
            assert!(key);
            idrs.push(bytes.clone());
        }
        drop(encoder);
        drop(texture);
        for data in idrs {
            verify_idr(&data, w, h);
        }
    }
}

#[test]
#[ignore = "requires a hardware HEVC encoder and HEVC decoder"]
fn memory() {
    check(MftFactory::Hardware);
}

#[test]
#[ignore = "requires a D3D11-aware hardware HEVC encoder and HEVC decoder"]
fn dxgi() {
    check(MftFactory::Dxgi);
}
