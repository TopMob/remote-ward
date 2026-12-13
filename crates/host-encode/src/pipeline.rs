use crate::{
    session::Session, worker::Worker, EncodeError, EncoderFactory, FrameInfo, Output, Settings,
};
use core_protocol::VideoCodec;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::{
    Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    },
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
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
    Direct(Session<ID3D11Texture2D>),
    Worker(Worker<ID3D11Texture2D>, ID3D11DeviceContext),
}

pub struct Pipeline {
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
        matches!(self.active, Some((_, Execution::Worker(..))))
    }

    pub fn idle(&mut self) {
        self.active = None;
        self.retry = None;
    }
    pub fn reset(&mut self) {
        self.idle();
        self.source = None;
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
        let mut failure = EncodeError::EncoderNotFound(settings.codec);
        let backend =
            self.factories
                .iter()
                .find_map(|factory| match factory.open(device, *size, settings) {
                    Ok(encoder) => Some(encoder),
                    Err(error) => {
                        tracing::debug!(%error,"encoder candidate unavailable");
                        failure = error;
                        None
                    }
                });
        let Some(backend) = backend else {
            self.retry = Some((settings.codec, Instant::now() + Duration::from_secs(2)));
            return Err(failure);
        };
        let session = Session::new(backend, settings);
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
            Execution::Direct(session) => {
                session.process(frame.texture, frame.reusable, info, output)
            }
            Execution::Worker(worker, context) => worker.submit(info, output.clone(), |owned| {
                // SAFETY: Same protected immediate context, device, dimensions and BGRA format.
                // Submit the copy before the borrowed WGC surface returns to its pool.
                unsafe {
                    context.CopyResource(owned, frame.texture);
                }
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
