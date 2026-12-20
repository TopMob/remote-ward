use crate::EncodeError;
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::{
    Foundation::RECT,
    Graphics::{Direct3D11::*, Dxgi::Common::*},
};

mod compute;

const RGB: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
const YUV: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;

fn rect(size: (u32, u32)) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: size.0 as i32,
        bottom: size.1 as i32,
    }
}

fn texture(
    device: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D, EncodeError> {
    // SAFETY: One non-multisampled mip, no initial CPU data.
    unsafe {
        let mut tex = None;
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: bind.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut tex),
        )?;
        tex.ok_or(EncodeError::DeviceLost)
    }
}

pub(crate) fn video_input(
    device: &ID3D11Device,
    size: (u32, u32),
) -> Result<ID3D11Texture2D, EncodeError> {
    texture(
        device,
        size,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_RENDER_TARGET,
    )
}

pub(crate) fn probe_frame(
    device: &ID3D11Device,
    src: (u32, u32),
) -> Result<ID3D11Texture2D, EncodeError> {
    // SAFETY: Verify the capture device was protected at initialization.
    unsafe {
        let immediate = device.GetImmediateContext()?;
        let protection = immediate.cast::<ID3D11Multithread>()?;
        if !protection.GetMultithreadProtected().as_bool() {
            return Err(EncodeError::Unsupported("unprotected video context"));
        }

        let probe = video_input(device, src)?;
        let mut target = None;
        device.CreateRenderTargetView(&probe, None, Some(&mut target))?;
        immediate.ClearRenderTargetView(&target.ok_or(EncodeError::DeviceLost)?, &[0., 0., 0., 1.]);
        Ok(probe)
    }
}

pub(crate) struct Processor(Backend);
enum Backend {
    Video(Video),
    Compute(compute::Compute),
}

impl Processor {
    pub fn new(
        device: &ID3D11Device,
        src: (u32, u32),
        dst: (u32, u32),
        fps: u32,
    ) -> Result<Self, EncodeError> {
        Self::prepare(device, src, dst, || Video::new(device, src, dst, fps))
    }

    fn prepare(
        device: &ID3D11Device,
        src: (u32, u32),
        dst: (u32, u32),
        video: impl FnOnce() -> Result<Video, EncodeError>,
    ) -> Result<Self, EncodeError> {
        let probe = probe_frame(device, src)?;
        // SAFETY: Both converters submit work on the protected device.
        unsafe {
            let trial = |backend| -> Result<Self, EncodeError> {
                let processor = Self(backend);
                processor.convert(&probe)?;
                device.GetDeviceRemovedReason()?;
                Ok(processor)
            };
            match video().map(Backend::Video).and_then(trial) {
                Ok(p) => Ok(p),
                Err(error) => {
                    device.GetDeviceRemovedReason()?;
                    tracing::debug!(%error,"video processor unavailable, trying compute");
                    let p = trial(Backend::Compute(compute::Compute::new(device, src, dst)?))?;
                    tracing::info!("using compute for NV12 scaling");
                    Ok(p)
                }
            }
        }
    }

    pub fn output(&self) -> &ID3D11Texture2D {
        match &self.0 {
            Backend::Video(v) => &v.output,
            Backend::Compute(c) => c.output(),
        }
    }

    pub fn worker_slots(
        &mut self,
        device: &ID3D11Device,
    ) -> Result<[ID3D11Texture2D; 2], EncodeError> {
        match &mut self.0 {
            Backend::Video(v) => v.worker_slots(device),
            Backend::Compute(c) => c.worker_slots(device),
        }
    }

    pub fn convert(&self, input: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, EncodeError> {
        self.convert_into(input, self.output())?;
        Ok(self.output())
    }

    pub fn convert_into(
        &self,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
    ) -> Result<(), EncodeError> {
        match &self.0 {
            Backend::Video(v) => v.convert_into(input, output),
            Backend::Compute(c) => c.convert_into(input, output),
        }
    }

    pub fn flush(&self) {
        match &self.0 {
            Backend::Video(v) => v.flush(),
            Backend::Compute(c) => c.flush(),
        }
    }
}

struct Video {
    device: ID3D11VideoDevice,
    immediate: ID3D11DeviceContext,
    context: ID3D11VideoContext1,
    formats: ID3D11VideoProcessorEnumerator1,
    processor: ID3D11VideoProcessor,
    view: ID3D11VideoProcessorOutputView,
    output: ID3D11Texture2D,
    extra: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

impl Video {
    pub fn new(
        device: &ID3D11Device,
        src: (u32, u32),
        dst: (u32, u32),
        fps: u32,
    ) -> Result<Self, EncodeError> {
        let video = device.cast::<ID3D11VideoDevice>()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            OutputFrameRate: rate,
            InputWidth: src.0,
            InputHeight: src.1,
            OutputWidth: dst.0,
            OutputHeight: dst.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: All resources and views share one device. The immediate context
        // is protected during setup and submission. No context state is shared
        // with the capture backend's graphics pipeline.
        unsafe {
            let immediate = device.GetImmediateContext()?;
            let context = immediate.cast::<ID3D11VideoContext1>()?;
            let formats = video
                .CreateVideoProcessorEnumerator(&desc)?
                .cast::<ID3D11VideoProcessorEnumerator1>()?;
            if formats.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)?
                & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
                == 0
                || formats.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)?
                    & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32
                    == 0
                || !formats
                    .CheckVideoProcessorFormatConversion(
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        RGB,
                        DXGI_FORMAT_NV12,
                        YUV,
                    )?
                    .as_bool()
            {
                return Err(EncodeError::Unsupported("BGRA to BT.709 NV12 conversion"));
            }
            let processor = video.CreateVideoProcessor(&formats, 0)?;
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, RGB);
            context.VideoProcessorSetOutputColorSpace1(&processor, YUV);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect(src)));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect(dst)));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect(dst)));
            let output = texture(device, dst, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?;
            let mut view = None;
            video.CreateVideoProcessorOutputView(
                &output,
                &formats,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            let converter = Self {
                device: video,
                immediate,
                context,
                formats,
                processor,
                view: view.ok_or(EncodeError::DeviceLost)?,
                output,
                extra: None,
            };
            Ok(converter)
        }
    }

    pub fn worker_slots(
        &mut self,
        device: &ID3D11Device,
    ) -> Result<[ID3D11Texture2D; 2], EncodeError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut texture = None;
        let mut view = None;
        // SAFETY: Duplicate the validated NV12 output on the same device.
        unsafe {
            self.output.GetDesc(&mut desc);
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or(EncodeError::DeviceLost)?;
            self.device.CreateVideoProcessorOutputView(
                &texture,
                &self.formats,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            self.extra = Some((texture.clone(), view.ok_or(EncodeError::DeviceLost)?));
            Ok([self.output.clone(), texture])
        }
    }

    pub fn convert_into(
        &self,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
    ) -> Result<(), EncodeError> {
        let target = if output == &self.output {
            &self.view
        } else {
            &self
                .extra
                .as_ref()
                .filter(|(texture, _)| texture == output)
                .ok_or(EncodeError::DeviceLost)?
                .1
        };
        // SAFETY: The input view owns a reference only through the blit. Release
        // the generated binding's ManuallyDrop field on both success and failure.
        unsafe {
            let mut view = None;
            self.device.CreateVideoProcessorInputView(
                input,
                &self.formats,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(view.ok_or(EncodeError::DeviceLost)?)),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                target,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            Ok(())
        }
    }

    pub fn flush(&self) {
        // SAFETY: `self.immediate` is the protected D3D11 immediate context for this device.
        unsafe {
            self.immediate.Flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};

    fn reference([b, g, r, _]: [u8; 4]) -> [u8; 3] {
        let (r, g, b) = (r as f64 / 255., g as f64 / 255., b as f64 / 255.);
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        [
            (16. + 219. * y).round() as u8,
            (128. + 112. * (b - y) / (1. - 0.0722)).round() as u8,
            (128. + 112. * (r - y) / (1. - 0.2126)).round() as u8,
        ]
    }

    #[test]
    fn limited_range_primary_colors() {
        assert_eq!(reference([0, 0, 0, 255]), [16, 128, 128]);
        assert_eq!(reference([255; 4]), [235, 128, 128]);
        assert_eq!(reference([0, 0, 255, 255]), [63, 102, 240]);
        assert_eq!(reference([255, 0, 0, 255]), [32, 240, 118]);
    }

    #[test]
    #[ignore = "requires D3D11 video processing"]
    fn hardware_bt709_scale_and_chroma() {
        check_conversion(false)
    }

    #[test]
    #[ignore = "requires D3D11 NV12 plane UAVs"]
    fn compute_fallback_bt709_scale_and_chroma() {
        check_conversion(true)
    }

    fn check_conversion(compute: bool) {
        let mut device = None;
        // SAFETY: The hardware device and initialized source remain alive through
        // all copies. Only this test maps a staging resource for color validation.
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
            let immediate = device.GetImmediateContext().unwrap();
            let _ = immediate
                .cast::<ID3D11Multithread>()
                .unwrap()
                .SetMultithreadProtected(true);
            let colors = [
                [0u8, 0, 0, 255],
                [255; 4],
                [0, 0, 255, 255],
                [0, 255, 0, 255],
                [255, 0, 0, 255],
                [48, 128, 192, 255],
            ];
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 1920,
                Height: 1080,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let mut input = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut input))
                .unwrap();
            let input = input.unwrap();
            for (w, h, fps) in [(960, 540, 15), (1280, 720, 30)] {
                let mut p = Processor::prepare(&device, (1920, 1080), (w, h), || {
                    if compute {
                        Err(EncodeError::Unsupported("test"))
                    } else {
                        Video::new(&device, (1920, 1080), (w, h), fps)
                    }
                })
                .unwrap();
                assert_eq!(matches!(p.0, Backend::Compute(_)), compute);
                let slots = p.worker_slots(&device).unwrap();
                let mut staging = None;
                device
                    .CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: w,
                            Height: h,
                            Format: DXGI_FORMAT_NV12,
                            Usage: D3D11_USAGE_STAGING,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            ..desc
                        },
                        None,
                        Some(&mut staging),
                    )
                    .unwrap();
                let staging = staging.unwrap();
                for (pass, slot) in slots.iter().cycle().take(4).enumerate() {
                    let shift = pass * 320;
                    let pixels: Vec<_> = (0..1920 * 1080)
                        .map(|i| colors[((i + shift) % 1920) / 320])
                        .collect();
                    immediate.UpdateSubresource(
                        &input,
                        0,
                        None,
                        pixels.as_ptr().cast(),
                        1920 * 4,
                        0,
                    );
                    p.convert_into(&input, slot).unwrap();
                    immediate.CopyResource(&staging, slot);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    immediate
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .unwrap();
                    let at = |x: u32, y: u32| {
                        *mapped
                            .pData
                            .cast::<u8>()
                            .add((y * mapped.RowPitch + x) as usize)
                    };
                    let mut samples = Vec::new();
                    for i in 0..colors.len() {
                        let color = colors[(i + pass) % colors.len()];
                        let x = ((2 * i as u32 + 1) * w / 12) & !1;
                        for y in [0, h / 2, h - 1] {
                            samples.push((
                                [at(x, y), at(x, h + y / 2), at(x + 1, h + y / 2)],
                                reference(color),
                            ));
                        }
                    }
                    immediate.Unmap(&staging, 0);
                    for (actual, expected) in samples {
                        assert!(
                            actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 3),
                            "{w}x{h}: {actual:?} vs {expected:?}"
                        );
                    }
                }

                // Amortize a single blocking readback across a warm batch. This
                // measures sustained throughput, not individual frame latency.
                let start = std::time::Instant::now();
                for slot in slots.iter().cycle().take(64) {
                    p.convert_into(&input, slot).unwrap();
                }
                immediate.CopyResource(&staging, &slots[1]);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                immediate
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                immediate.Unmap(&staging, 0);
                eprintln!(
                    "{} {w}x{h} batch mean {:.3} ms/frame",
                    if compute {
                        "compute"
                    } else {
                        "video processor"
                    },
                    start.elapsed().as_secs_f64() * 1000. / 64.
                );
            }
        }
    }
}
