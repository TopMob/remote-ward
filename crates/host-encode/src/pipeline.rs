use crate::{processor::Processor, InputFormat};
use crate::{
    session::Session, worker::Worker, EncodeError, EncoderFactory, FrameInfo, Output, Settings,
};
use core_protocol::{StreamSize, VideoCodec};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::{
    Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    },
    Dxgi::{Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC}, IDXGIDevice},
};

pub struct CaptureFrame<'a> {
    pub texture: &'a ID3D11Texture2D,
    pub device: &'a ID3D11Device,
    pub size: (u32, u32),
    pub reusable: bool,
}

impl<'a> CaptureFrame<'a> {
    /// # Safety
    /// The pointers must refer to the current frame and its D3D11 device for the
    /// entire borrow. Set reusable only for stable, registerable capture surfaces.
    pub unsafe fn borrow(
        texture: &'a *mut std::ffi::c_void,
        device: &'a *mut std::ffi::c_void,
        size: (u32, u32),
        reusable: bool,
    ) -> Result<Self, EncodeError> {
        Ok(Self {
            texture: unsafe { ID3D11Texture2D::from_raw_borrowed(texture) }
                .ok_or(EncodeError::DeviceLost)?,
            device: unsafe { ID3D11Device::from_raw_borrowed(device) }
                .ok_or(EncodeError::DeviceLost)?,
            size,
            reusable,
        })
    }
}

enum Execution {
    Scaled(Session<ID3D11Texture2D>, Processor),
    ScaledWorker(Worker<ID3D11Texture2D>, Processor),
    Direct(Session<ID3D11Texture2D>),
    Worker(Worker<ID3D11Texture2D>, ID3D11DeviceContext),
}

#[derive(Default)]
struct Cadence {
    session: u64,
    fps: u32,
    next: u64,
}

impl Cadence {
    fn admit(&mut self, session: u64, fps: u32, timestamp_us: u64) -> bool {
        // Keep deadlines in microseconds times FPS to avoid rounding each interval.
        const PERIOD: u64 = 1_000_000;
        let now = timestamp_us.saturating_mul(u64::from(fps));
        let jitter = u64::from(fps) * 500;
        if self.session != session || self.fps != fps {
            self.session = session;
            self.fps = fps;
            self.next = now;
        }
        if now.saturating_add(jitter) < self.next {
            return false;
        }
        // Keep phase across ordinary late callbacks, discard debt after a stall.
        if now.saturating_sub(self.next) >= PERIOD {
            self.next = now;
        }
        self.next = self.next.saturating_add(PERIOD);
        true
    }
}

pub struct Pipeline {
    cadence: Cadence,
    limit: StreamSize,
    factories: Vec<Box<dyn EncoderFactory>>,
    active: Option<(VideoCodec, Execution)>,
    source: Option<(ID3D11Device, (u32, u32), bool)>,
    retry: Option<(VideoCodec, Instant)>,
    threaded: bool,
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new(
            Box::new(crate::nvenc::NvencFactory),
            std::env::var("REMOTE_WARD_ENCODE_WORKER").as_deref() == Ok("1"),
        )
    }
}

impl Pipeline {
    pub fn new(factory: Box<dyn EncoderFactory>, threaded: bool) -> Self {
        Self {
            cadence: Cadence::default(),
            limit: StreamSize::Native,
            factories: vec![factory],
            active: None,
            source: None,
            retry: None,
            threaded,
        }
    }
    pub fn add_fallback(&mut self, factory: Box<dyn EncoderFactory>) {
        self.factories.push(factory);
    }
    pub fn uses_worker(&self) -> bool {
        matches!(
            self.active,
            Some((_, Execution::Worker(..) | Execution::ScaledWorker(..)))
        )
    }

    pub fn admit(&mut self, session: u64, fps: u32, timestamp_us: u64) -> bool {
        self.cadence.admit(session, fps, timestamp_us)
    }

    pub fn idle(&mut self) {
        self.cadence = Cadence::default();
        self.active = None;
        self.retry = None;
    }
    pub fn reset(&mut self) {
        self.idle();
        self.source = None;
    }
    pub fn limit(&self) -> StreamSize {
        self.limit
    }

    pub fn set_limit(&mut self, limit: StreamSize) {
        if self.limit != limit {
            self.idle();
            self.limit = limit;
        }
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|(_, size, _)| *size)
    }
    pub fn codec(&self) -> Option<VideoCodec> {
        self.active.as_ref().map(|(codec, _)| *codec)
    }
    /// Invalidate registrations and queued surfaces on every device or mode change.
    pub fn bind(&mut self, frame: &CaptureFrame<'_>) -> Result<bool, EncodeError> {
        if self.source.as_ref().is_some_and(|(d, size, reusable)| {
            d.as_raw() == frame.device.as_raw()
                && *size == frame.size
                && *reusable == frame.reusable
        }) {
            return Ok(false);
        }
        self.reset();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Capture holds both interfaces for this callback.
        unsafe {
            frame.texture.GetDesc(&mut desc);
        }
        if !core_protocol::valid_stream_size(frame.size.0, frame.size.1)
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.SampleDesc.Count != 1
            || (desc.Width, desc.Height) != frame.size
            || desc.ArraySize != 1
            || desc.MipLevels != 1
        {
            return Err(EncodeError::Unsupported(
                "expected a single BGRA8 desktop surface",
            ));
        }
        if unsafe { frame.texture.GetDevice()? }.as_raw() != frame.device.as_raw() {
            return Err(EncodeError::DeviceLost);
        }
        if let Ok(device) = frame.device.cast::<IDXGIDevice>() {
            if let Ok(desc) = unsafe { device.GetAdapter().and_then(|adapter| adapter.GetDesc()) } {
                let name = String::from_utf16_lossy(&desc.Description);
                tracing::info!(
                    stage = "capture_device",
                    adapter = name.trim_end_matches('\0'),
                    vendor_id = desc.VendorId,
                    device_id = desc.DeviceId,
                    width = frame.size.0,
                    height = frame.size.1,
                    "capture adapter bound to encoder pipeline"
                );
            }
        }
        self.source = Some((frame.device.clone(), frame.size, frame.reusable));
        Ok(true)
    }

    pub fn prepare(&mut self, settings: Settings) -> Result<(), EncodeError> {
        if self.codec() == Some(settings.codec) {
            return Ok(());
        }
        if self
            .retry
            .is_some_and(|(c, until)| c == settings.codec && Instant::now() < until)
        {
            return Err(EncodeError::Busy);
        }
        let (device, size, reusable) = self.source.as_ref().ok_or(EncodeError::DeviceLost)?;
        self.active = None;
        let dst = self.limit.fit(*size);
        let processor = if dst != *size {
            match Processor::new(device, *size, dst, settings.fps) {
                Ok(p) => Some(p),
                Err(err) => {
                    self.retry = Some((settings.codec, Instant::now() + Duration::from_secs(2)));
                    return Err(err);
                }
            }
        } else {
            None
        };
        let format = if processor.is_some() {
            InputFormat::Nv12
        } else {
            InputFormat::Bgra
        };
        let mut failure = EncodeError::EncoderNotFound(settings.codec);
        let backend = self.factories.iter().find_map(|factory| {
            let candidate = factory
                .open(device, dst, format, settings)
                .and_then(|mut encoder| {
                    // A successful open does not prove registration or bitstream output.
                    // Keep the scaled surface registered, release the native test texture.
                    let native;
                    let surface = match &processor {
                        Some(p) => p.output(),
                        None => {
                            native = crate::processor::probe_frame(device, dst)?;
                            &native
                        }
                    };
                    let mut probe = Vec::new();
                    let (keyframe, _) =
                        encoder.encode(surface, true, processor.is_some(), &mut probe)?;
                    if !keyframe || probe.is_empty() {
                        return Err(EncodeError::Unsupported("incomplete encoder refresh"));
                    }
                    Ok(encoder)
                });
            match candidate {
                Ok(encoder) => Some(encoder),
                Err(error) => {
                    tracing::debug!(?format, %error, "encoder candidate unavailable");
                    failure = error;
                    None
                }
            }
        });
        let Some(backend) = backend else {
            self.retry = Some((settings.codec, Instant::now() + Duration::from_secs(2)));
            return Err(failure);
        };
        let session = Session::new(backend, settings);
        if let Some(mut processor) = processor {
            let slots = if self.threaded && *reusable {
                processor
                    .worker_slots(device)
                    .map_err(|error| {
                        tracing::warn!(%error,"using synchronous NV12 conversion");
                    })
                    .ok()
            } else {
                None
            };
            let execution = match slots {
                Some(slots) => Execution::ScaledWorker(
                    Worker::start(session, slots).map_err(EncodeError::WorkerStart)?,
                    processor,
                ),
                None => Execution::Scaled(session, processor),
            };
            self.active = Some((settings.codec, execution));
            self.retry = None;
            return Ok(());
        }
        // Desktop Duplication must not race bitstream locking on a shared device.
        let textures = if self.threaded && *reusable {
            match worker_surfaces(device, *size) {
                Ok(resources) => Some(resources),
                Err(error) => {
                    tracing::warn!(%error,"using direct desktop input");
                    None
                }
            }
        } else {
            None
        };
        let execution = match textures {
            Some((context, slots)) => Execution::Worker(
                Worker::start(session, slots).map_err(EncodeError::WorkerStart)?,
                context,
            ),
            None => Execution::Direct(session),
        };
        self.active = Some((settings.codec, execution));
        self.retry = None;
        Ok(())
    }

    pub fn submit(
        &mut self,
        frame: &CaptureFrame<'_>,
        info: FrameInfo,
        output: &Output,
    ) -> Result<(), EncodeError> {
        self.bind(frame)?;
        self.prepare(info.settings)?;
        let result = match &mut self.active.as_mut().unwrap().1 {
            Execution::ScaledWorker(worker, processor) => {
                worker.submit(info, output.clone(), |owned| {
                    processor.convert_into(frame.texture, owned)
                })
            }
            Execution::Scaled(session, processor) => processor
                .convert(frame.texture)
                .and_then(|surface| session.process(surface, true, info, output)),
            Execution::Direct(session) => {
                session.process(frame.texture, frame.reusable, info, output)
            }
            Execution::Worker(worker, context) => worker.submit(info, output.clone(), |owned| {
                // SAFETY: Same protected immediate context, device, dimensions and BGRA format.
                // Submit the copy before the borrowed WGC surface returns to its pool.
                unsafe {
                    context.CopyResource(owned, frame.texture);
                }
                Ok(())
            }),
        };
        if let Err(ref error) = result {
            if !matches!(error, EncodeError::Busy) {
                self.active = None;
                self.retry = Some((
                    info.settings.codec,
                    Instant::now() + Duration::from_millis(250),
                ));
            }
        }
        result
    }
}

fn worker_surfaces(
    device: &ID3D11Device,
    (width, height): (u32, u32),
) -> Result<(ID3D11DeviceContext, [ID3D11Texture2D; 2]), EncodeError> {
    let context = unsafe { device.GetImmediateContext()? };
    let protection = context.cast::<ID3D11Multithread>()?;
    unsafe {
        let _ = protection.SetMultithreadProtected(true);
    }
    if !unsafe { protection.GetMultithreadProtected() }.as_bool() {
        return Err(EncodeError::Unsupported("unprotected D3D11 context"));
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let create = || -> Result<ID3D11Texture2D, EncodeError> {
        let mut texture = None;
        // SAFETY: The texture is initialized by CopyResource before submission.
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        }
        texture.ok_or(EncodeError::DeviceLost)
    };
    Ok((context, [create()?, create()?]))
}

#[cfg(test)]
mod cadence_tests {
    use super::Cadence;

    #[test]
    fn exact_rate_from_fast_capture_without_rounding_drift() {
        for fps in [15, 30, 60, 120, 144] {
            let mut gate = Cadence::default();
            let count = (0..1440)
                .filter(|i| gate.admit(1, fps, i * 1_000_000 / 144))
                .count();
            assert_eq!(count, fps as usize * 10);
        }
    }

    #[test]
    fn early_callbacks_changes_and_stalls() {
        let mut gate = Cadence::default();
        assert!(gate.admit(1, 60, 0));
        assert!(gate.admit(1, 60, 16_500));
        assert!(!gate.admit(1, 60, 17_000));
        assert!(gate.admit(1, 15, 18_000));
        assert!(gate.admit(2, 15, 19_000));
        assert!(gate.admit(2, 15, 5_000_000));
        assert!(!gate.admit(2, 15, 5_001_000));
        assert!(gate.admit(2, 15, 5_066_666));
    }
}
