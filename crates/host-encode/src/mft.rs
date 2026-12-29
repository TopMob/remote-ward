//! Windows H.264 and HEVC encoding. Keep all Media Foundation objects in one MTA.
//! A staging texture provides packed NV12 even on devices without a DXGI manager.
use crate::{EncodeError, Encoder, EncoderFactory, InputFormat, Settings};
use core_protocol::VideoCodec;
use std::{
    mem::ManuallyDrop,
    sync::{mpsc, Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, GUID, VARIANT},
    Win32::{
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
        Media::MediaFoundation::*,
        System::Com::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Factory {
    Hardware,
    Software,
    Dxgi,
}
type Result<T> = std::result::Result<T, EncodeError>;
type Answer = Result<(Vec<u8>, bool)>;

mod bitstream;
use bitstream::{finish_unit, MAX_UNIT};

struct Request {
    scratch: Vec<u8>,
    input: ID3D11Texture2D,
    settings: Settings,
    refresh: bool,
}
struct WorkerPermit;
static WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
impl WorkerPermit {
    fn acquire() -> Result<Self> {
        use std::sync::atomic::Ordering::Relaxed;
        if WORKERS.fetch_add(1, Relaxed) >= 4 {
            WORKERS.fetch_sub(1, Relaxed);
            return Err(EncodeError::Busy);
        }
        Ok(Self)
    }
}
impl Drop for WorkerPermit {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}
struct Handle {
    adapter: Arc<OnceLock<i64>>,
    tx: Option<mpsc::SyncSender<Request>>,
    rx: mpsc::Receiver<Answer>,
    worker: Option<thread::JoinHandle<()>>,
    settings: Settings,
}
impl Drop for Handle {
    fn drop(&mut self) {
        if self.tx.take().is_some() {
            let _ = self.rx.recv_timeout(Duration::from_millis(100));
        }
        if let Some(t) = self.worker.take().filter(|t| t.is_finished()) {
            let _ = t.join();
        }
    }
}
fn output_format(codec: VideoCodec) -> (GUID, u32) {
    match codec {
        VideoCodec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_Base.0 as u32),
        VideoCodec::HEVC => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
    }
}

fn validate_settings(settings: Settings) -> Result<()> {
    if settings.fps == 0 || !(1..=u32::MAX / 1000).contains(&settings.bitrate_kbps) {
        return Err(EncodeError::Unsupported("invalid MFT rate"));
    }
    Ok(())
}

fn matches_nv12(desc: &D3D11_TEXTURE2D_DESC, size: (u32, u32)) -> bool {
    desc.Format == DXGI_FORMAT_NV12
        && (desc.Width, desc.Height) == size
        && desc.ArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1
}

impl EncoderFactory for Factory {
    fn open(
        &self,
        device: &ID3D11Device,
        size: (u32, u32),
        format: InputFormat,
        settings: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>> {
        if (*self == Factory::Software && settings.codec != VideoCodec::H264)
            || format != InputFormat::Nv12
        {
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        if !core_protocol::valid_stream_size(size.0, size.1) {
            return Err(EncodeError::Unsupported("invalid NV12 dimensions"));
        }
        validate_settings(settings)?;
        let (tx, requests) = mpsc::sync_channel::<Request>(1);
        let (answers, rx) = mpsc::channel();
        let device = device.clone();
        let mode = *self;
        let hardware = mode != Factory::Software;
        let permit = WorkerPermit::acquire()?;
        let adapter = Arc::new(OnceLock::new());
        let selected = adapter.clone();
        let worker = thread::Builder::new()
            .name(format!("mft-{:?}", settings.codec))
            .spawn(move || {
                let _permit = permit;
                let run = || -> Result<()> {
                    let _mf = Runtime::new()?;
                    let dxgi = (mode == Factory::Dxgi).then_some(&device);
                    let adapter = if settings.codec == VideoCodec::HEVC {
                        // SAFETY: The worker holds the capture device throughout enumeration.
                        let id = unsafe {
                            device
                                .cast::<IDXGIDevice>()?
                                .GetAdapter()?
                                .GetDesc()?
                                .AdapterLuid
                        };
                        Some((i64::from(id.HighPart) << 32) | i64::from(id.LowPart))
                    } else {
                        None
                    };
                    let mut codec = Transform::open(hardware, size, settings, dxgi, adapter)?;
                    if let Some(luid) = codec.adapter {
                        let _ = selected.set(luid);
                    }
                    let mut profile = std::env::var("REMOTE_WARD_MFT_PROFILE")
                        .is_ok_and(|v| v == "1")
                        .then(|| Vec::with_capacity(60));
                    let mut staging = None;
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: size.0,
                        Height: size.1,
                        Format: DXGI_FORMAT_NV12,
                        ArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    };
                    if dxgi.is_none() {
                        // SAFETY: A read-only staging resource matching the NV12 input.
                        unsafe {
                            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
                        }
                    }
                    let ctx = unsafe { device.GetImmediateContext()? };
                    let mut current = settings;
                    for job in requests {
                        let mut refresh = job.refresh;
                        if job.settings.fps != current.fps
                            || (job.settings.bitrate_kbps != current.bitrate_kbps
                                && codec.rate(job.settings).is_err())
                        {
                            codec = Transform::open(hardware, size, job.settings, dxgi, adapter)?;
                            refresh = true;
                        }
                        current = job.settings;
                        // Copy the mapped NV12 planes straight into the MFT sample,
                        // respecting pitch. Unmap before ProcessInput or any event wait.
                        let started = Instant::now();
                        let mut map_us = 0u64;
                        let mut copy_us = 0u64;
                        // SAFETY: The job retains its texture until the transform has consumed the input.
                        unsafe {
                            let mut input_desc = D3D11_TEXTURE2D_DESC::default();
                            job.input.GetDesc(&mut input_desc);
                            if !matches_nv12(&input_desc, size)
                                || job.input.GetDevice()?.as_raw() != device.as_raw()
                            {
                                return Err(EncodeError::DeviceLost);
                            }
                        }
                        let surface = dxgi.map(|_| &job.input);
                        let out =
                            codec.frame(refresh, job.scratch, surface, |dst, len| unsafe {
                                let staging = staging.as_ref().ok_or(EncodeError::DeviceLost)?;
                                ctx.CopyResource(staging, &job.input);
                                let before_map = Instant::now();
                                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                                let before_copy = Instant::now();
                                map_us = before_copy.duration_since(before_map).as_micros() as u64;
                                if map.RowPitch < size.0 || map.pData.is_null() {
                                    ctx.Unmap(staging, 0);
                                    return Err(EncodeError::DeviceLost);
                                }
                                let pitch = map.RowPitch as usize;
                                let width = size.0 as usize;
                                let src = map.pData.cast::<u8>();
                                if pitch == width {
                                    std::ptr::copy_nonoverlapping(src, dst, len);
                                } else {
                                    for row in 0..len / width {
                                        std::ptr::copy_nonoverlapping(
                                            src.add(row * pitch),
                                            dst.add(row * width),
                                            width,
                                        );
                                    }
                                }
                                copy_us = before_copy.elapsed().as_micros() as u64;
                                ctx.Unmap(staging, 0);
                                Ok(())
                            })?;
                        if let Some(samples) = profile.as_mut() {
                            let other = (started.elapsed().as_micros() as u64)
                                .saturating_sub(map_us + copy_us);
                            samples.push([map_us, copy_us, other]);
                            if samples.len() == 60 {
                                let mut p95 = [0; 3];
                                for i in 0..3 {
                                    samples.sort_unstable_by_key(|s| s[i]);
                                    p95[i] = samples[56][i];
                                }
                                tracing::info!(
                                    ?mode,
                                    codec = ?current.codec,
                                    map_us = p95[0],
                                    copy_us = p95[1],
                                    processing_us = p95[2],
                                    "MFT p95 (60 frames)"
                                );
                                samples.clear();
                            }
                        }
                        if answers.send(Ok(out)).is_err() {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(e) = run() {
                    let _ = answers.send(Err(e));
                }
            })
            .map_err(EncodeError::WorkerStart)?;
        Ok(Box::new(Handle {
            adapter,
            tx: Some(tx),
            rx,
            worker: Some(worker),
            settings,
        }))
    }
}
impl Handle {
    fn receive(&mut self, timeout: Duration) -> Answer {
        match self.rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(EncodeError::WorkerStopped),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.tx.take();
                Err(EncodeError::Timeout("MFT worker response"))
            }
        }
    }
}
impl Encoder<ID3D11Texture2D> for Handle {
    fn adapter_luid(&self) -> Option<i64> {
        self.adapter.get().copied()
    }

    fn reconfigure(&mut self, s: Settings) -> Result<()> {
        if s.codec != self.settings.codec {
            return Err(EncodeError::Unsupported("codec change requires reopen"));
        }
        validate_settings(s)?;
        self.settings = s;
        Ok(())
    }
    fn encode(
        &mut self,
        input: &ID3D11Texture2D,
        refresh: bool,
        _: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64)> {
        let now = Instant::now();
        let sent = self
            .tx
            .as_ref()
            .ok_or(EncodeError::WorkerStopped)?
            .try_send(Request {
                scratch: std::mem::take(bytes),
                input: input.clone(),
                settings: self.settings,
                refresh,
            });
        if matches!(sent, Err(mpsc::TrySendError::Full(_))) {
            return Err(EncodeError::Busy);
        }
        let (mut output, key) = self.receive(Duration::from_secs(2))?;
        std::mem::swap(bytes, &mut output);
        Ok((key, now.elapsed().as_micros() as u64))
    }
}
struct Runtime;
impl Runtime {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, 0) {
                CoUninitialize();
                return Err(e.into());
            }
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn hardware_transforms(codec: VideoCodec, adapter: Option<i64>) -> Result<Vec<IMFActivate>> {
    let mut list = std::ptr::null_mut();
    let mut n = 0;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_format(codec).0,
    };
    // SAFETY: Both filters and the optional LUID blob remain valid during enumeration.
    // Move the activation references out before freeing the COM-allocated array.
    unsafe {
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        if let Some(id) = adapter {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or(EncodeError::DeviceLost)?;
            attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id.to_le_bytes())?;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &attrs,
                &mut list,
                &mut n,
            )?;
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut list,
                &mut n,
            )?;
        }
        if list.is_null() {
            return Ok(vec![]);
        }
        let result = std::slice::from_raw_parts_mut(list, n as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(result)
    }
}
struct Transform {
    codec: VideoCodec,
    adapter: Option<i64>,
    transform: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    api: ICodecAPI,
    events: Option<IMFMediaEventGenerator>,
    input: u32,
    output: u32,
    credits: u32,
    pts: i64,
    duration: i64,
    headers: Vec<u8>,
    size: u64,
    input_size: u32,
    input_info: MFT_INPUT_STREAM_INFO,
    reusable: Option<(IMFSample, IMFMediaBuffer)>,
}
impl Transform {
    fn open(
        hardware: bool,
        size: (u32, u32),
        settings: Settings,
        device: Option<&ID3D11Device>,
        adapter: Option<i64>,
    ) -> Result<Self> {
        if hardware {
            for activation in hardware_transforms(settings.codec, adapter)? {
                unsafe {
                    if let Ok(transform) = activation.ActivateObject::<IMFTransform>() {
                        let _ = activation.DetachObject();
                        if let Ok(mut codec) = Self::configure(transform, size, settings, device) {
                            codec.adapter = adapter;
                            let mut bytes = [0; 8];
                            let mut written = 0;
                            if adapter.is_none()
                                && activation
                                    .GetBlob(&MFT_ENUM_ADAPTER_LUID, &mut bytes, Some(&mut written))
                                    .is_ok()
                                && written == 8
                            {
                                codec.adapter = Some(i64::from_le_bytes(bytes));
                            }
                            return Ok(codec);
                        }
                    }
                }
            }
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        if settings.codec != VideoCodec::H264 {
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        let transform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::configure(transform, size, settings, None)
    }
    fn configure(
        t: IMFTransform,
        size: (u32, u32),
        s: Settings,
        device: Option<&ID3D11Device>,
    ) -> Result<Self> {
        unsafe {
            let events = if let Ok(attrs) = t.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    Some(t.cast()?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut manager = None;
            if let Some(dev) = device {
                if t.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                    return Err(EncodeError::Unsupported("MFT is not D3D11 aware"));
                }
                // SAFETY: The transform and manager share the MTA and the capture device.
                let mut token = 0;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let mgr = manager.as_ref().ok_or(EncodeError::DeviceLost)?;
                mgr.ResetDevice(dev, token)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)?;
            }
            let api: ICodecAPI = t.cast()?;
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
            let mut input = [0];
            let mut output = [0];
            let _ = t.GetStreamIDs(&mut input, &mut output);
            let (subtype, profile) = output_format(s.codec);
            for (subtype, compressed) in [(subtype, true), (MFVideoFormat_NV12, false)] {
                let ty = MFCreateMediaType()?;
                ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                ty.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0 as u64) << 32) | size.1 as u64)?;
                ty.SetUINT64(&MF_MT_FRAME_RATE, ((s.fps as u64) << 32) | 1)?;
                ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                if compressed {
                    ty.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate_kbps * 1000)?;
                    ty.SetUINT32(&MF_MT_VIDEO_PROFILE, profile)?;
                    t.SetOutputType(output[0], &ty, 0)?;
                } else {
                    ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0)?;
                    t.SetInputType(input[0], &ty, 0)?;
                }
            }
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let frame_size = ((size.0 as u64) << 32) | size.1 as u64;
            let headers = Self::read_headers(&t, output[0], s.codec, frame_size)?;
            let mut input_info = MFT_INPUT_STREAM_INFO::default();
            t.GetInputStreamInfo(input[0], &mut input_info)?;
            Ok(Self {
                codec: s.codec,
                adapter: None,
                size: frame_size,
                input_size: size.0 * size.1 * 3 / 2,
                input_info,
                reusable: None,
                transform: t,
                _manager: manager,
                api,
                events,
                input: input[0],
                output: output[0],
                credits: 0,
                pts: 0,
                duration: 10_000_000 / i64::from(s.fps.max(1)),
                headers,
            })
        }
    }
    fn matches_output(ty: &IMFMediaType, codec: VideoCodec, size: u64) -> bool {
        let (subtype, profile) = output_format(codec);
        // SAFETY: Only read attributes from a live media type in the worker MTA.
        unsafe {
            ty.GetGUID(&MF_MT_SUBTYPE).ok() == Some(subtype)
                && ty.GetUINT64(&MF_MT_FRAME_SIZE).ok() == Some(size)
                && (codec != VideoCodec::HEVC
                    || ty.GetUINT32(&MF_MT_VIDEO_PROFILE).unwrap_or(profile) == profile)
        }
    }

    fn read_headers(
        t: &IMFTransform,
        output: u32,
        codec: VideoCodec,
        size: u64,
    ) -> Result<Vec<u8>> {
        // SAFETY: The negotiated output type owns the blob for the duration of the copy.
        unsafe {
            let output_type = t.GetOutputCurrentType(output)?;
            if !Self::matches_output(&output_type, codec, size) {
                return Err(EncodeError::Unsupported("unexpected encoder output type"));
            }
            let size = output_type
                .GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
                .unwrap_or(0) as usize;
            if size > MAX_UNIT {
                return Err(EncodeError::Unsupported("oversized MFT sequence header"));
            }
            let mut headers = vec![0; size];
            if !headers.is_empty() {
                output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut headers, None)?;
            }
            Ok(headers)
        }
    }

    fn rate(&self, s: Settings) -> windows::core::Result<()> {
        unsafe {
            self.api.SetValue(
                &CODECAPI_AVEncCommonMeanBitRate,
                &VARIANT::from(s.bitrate_kbps * 1000),
            )
        }
    }
    fn wait(&mut self, input: bool) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        let until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < until {
            if input && self.credits > 0 {
                self.credits -= 1;
                return Ok(());
            }
            unsafe {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => {
                        e.GetStatus()?.ok()?;
                        let kind = e.GetType()? as i32;
                        if kind == METransformNeedInput.0 {
                            self.credits += 1;
                        }
                        if !input && kind == METransformHaveOutput.0 {
                            return Ok(());
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Err(EncodeError::Timeout("MFT event"))
    }
    fn frame(
        &mut self,
        refresh: bool,
        mut bytes: Vec<u8>,
        surface: Option<&ID3D11Texture2D>,
        fill: impl FnOnce(*mut u8, usize) -> Result<()>,
    ) -> Answer {
        self.wait(true)?;
        unsafe {
            if refresh && self.pts > 0 {
                self.api
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let mut ptr = std::ptr::null_mut();
            let (sample, buffer) = if let Some(texture) = surface {
                // SAFETY: Both resources belong to this transform's manager device. An
                // asynchronous MFT may outlive the caller's slot, so give it its own surface.
                let mut owned = None;
                if self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 == 0 {
                    let device = texture.GetDevice()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                    desc.MiscFlags = 0;
                    device.CreateTexture2D(&desc, None, Some(&mut owned))?;
                    device
                        .GetImmediateContext()?
                        .CopyResource(owned.as_ref().ok_or(EncodeError::DeviceLost)?, texture);
                }
                let buffer = MFCreateDXGISurfaceBuffer(
                    &ID3D11Texture2D::IID,
                    owned.as_ref().unwrap_or(texture),
                    0,
                    false,
                )?;
                buffer.SetCurrentLength(self.input_size)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                (sample, buffer)
            } else {
                let (sample, buffer) = match self.reusable.take() {
                    Some(pair) => pair,
                    None => {
                        let sample = MFCreateSample()?;
                        let buffer = MFCreateAlignedMemoryBuffer(
                            self.input_size.max(self.input_info.cbSize),
                            self.input_info.cbAlignment,
                        )?;
                        sample.AddBuffer(&buffer)?;
                        (sample, buffer)
                    }
                };
                buffer.Lock(&mut ptr, None, None)?;
                let result = fill(ptr, self.input_size as usize);
                buffer.Unlock()?;
                result?;
                buffer.SetCurrentLength(self.input_size)?;
                (sample, buffer)
            };
            sample.SetSampleTime(self.pts)?;
            sample.SetSampleDuration(self.duration)?;
            self.pts += self.duration;
            self.transform.ProcessInput(self.input, &sample, 0)?;
            // Some asynchronous transforms keep the sample. Only reuse a slot
            // when the transform explicitly guarantees synchronous consumption.
            if surface.is_none()
                && self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 != 0
            {
                self.reusable = Some((sample, buffer));
            }
            let mut changed = false;
            let out = loop {
                self.wait(false)?;
                let info = self.transform.GetOutputStreamInfo(self.output)?;
                let out = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                    let s = MFCreateSample()?;
                    let b = MFCreateAlignedMemoryBuffer(
                        info.cbSize.max(self.input_size),
                        info.cbAlignment,
                    )?;
                    s.AddBuffer(&b)?;
                    Some(s)
                } else {
                    None
                };
                let mut data = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
                    pSample: ManuallyDrop::new(out),
                    ..Default::default()
                };
                let r = self
                    .transform
                    .ProcessOutput(0, std::slice::from_mut(&mut data), &mut 0);
                let out = ManuallyDrop::into_inner(data.pSample);
                drop(ManuallyDrop::into_inner(data.pEvents));
                if r.as_ref()
                    .is_err_and(|e| e.code() == MF_E_TRANSFORM_STREAM_CHANGE)
                    && !changed
                {
                    let ty = (0..32)
                        .map_while(|i| self.transform.GetOutputAvailableType(self.output, i).ok())
                        .find(|ty| Self::matches_output(ty, self.codec, self.size))
                        .ok_or(EncodeError::Unsupported("unexpected encoder output type"))?;
                    self.transform.SetOutputType(self.output, &ty, 0)?;
                    self.headers =
                        Self::read_headers(&self.transform, self.output, self.codec, self.size)?;
                    changed = true;
                    continue;
                }
                r?;
                break out.ok_or(EncodeError::Unsupported("empty MFT output"))?;
            };
            let b = out.ConvertToContiguousBuffer()?;
            let mut len = 0;
            b.Lock(&mut ptr, None, Some(&mut len))?;
            bytes.clear();
            if len > 0 && len as usize <= MAX_UNIT {
                bytes.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
            }
            b.Unlock()?;
            finish_unit(self.codec, bytes, &self.headers, refresh || changed)
        }
    }
}
impl Drop for Transform {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_change_must_preserve_hevc_main_and_dimensions() {
        let _mf = Runtime::new().unwrap();
        let size = (1920u64 << 32) | 1080;
        // SAFETY: The empty test media type and its attributes live inside the MF runtime.
        unsafe {
            let ty = MFCreateMediaType().unwrap();
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC).unwrap();
            ty.SetUINT64(&MF_MT_FRAME_SIZE, size).unwrap();
            ty.SetUINT32(&MF_MT_VIDEO_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)
                .unwrap();
            assert!(Transform::matches_output(&ty, VideoCodec::HEVC, size));
            assert!(!Transform::matches_output(&ty, VideoCodec::HEVC, size + 2));
            assert!(!Transform::matches_output(&ty, VideoCodec::H264, size));
            ty.SetUINT32(
                &MF_MT_VIDEO_PROFILE,
                eAVEncH265VProfile_Main_420_10.0 as u32,
            )
            .unwrap();
            assert!(!Transform::matches_output(&ty, VideoCodec::HEVC, size));
        }
    }

    #[test]
    fn worker_timeout_closes_requests_and_preserves_failure_kind() {
        let (tx, requests) = mpsc::sync_channel(1);
        let (_answers, rx) = mpsc::channel();
        let mut handle = Handle {
            adapter: Arc::default(),
            tx: Some(tx),
            rx,
            worker: None,
            settings: Settings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_kbps: 10_000,
            },
        };
        assert!(matches!(
            handle.receive(Duration::ZERO),
            Err(EncodeError::Timeout(_))
        ));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn rejects_incompatible_surfaces_and_invalid_rates() {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 360,
            Format: DXGI_FORMAT_NV12,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let size = (640, 360);
        assert!(matches_nv12(&desc, size));
        for other in [
            D3D11_TEXTURE2D_DESC {
                ArraySize: 2,
                ..desc
            },
            D3D11_TEXTURE2D_DESC {
                MipLevels: 2,
                ..desc
            },
            D3D11_TEXTURE2D_DESC {
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 2,
                    Quality: 0,
                },
                ..desc
            },
        ] {
            assert!(!matches_nv12(&other, size));
        }
        let s = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 650,
            fps: 30,
        };
        assert!(validate_settings(s).is_ok());
        assert!(validate_settings(Settings { fps: 0, ..s }).is_err());
        assert!(validate_settings(Settings {
            bitrate_kbps: u32::MAX,
            ..s
        })
        .is_err());
    }

    #[test]
    #[ignore = "requires Windows Media Foundation H.264 encoder"]
    fn software_refresh() {
        check_refresh(false);
    }
    #[test]
    #[ignore = "requires a hardware H.264 MFT with low latency support"]
    fn hardware_refresh() {
        check_refresh(true);
    }
    fn check_refresh(hardware: bool) {
        thread::spawn(move || {
            let _mf = Runtime::new().unwrap();
            let s = Settings {
                codec: VideoCodec::H264,
                fps: 30,
                bitrate_kbps: 1500,
            };
            let mut codec = Transform::open(hardware, (1280, 720), s, None, None).unwrap();
            for refresh in [true, false, true] {
                let (data, key) = codec
                    .frame(refresh, Vec::new(), None, |ptr, len| {
                        assert_eq!(len, 1280 * 720 * 3 / 2);
                        unsafe { ptr.write_bytes(128, len) };
                        Ok(())
                    })
                    .unwrap();
                assert!(!data.is_empty());
                assert!(!refresh || key);
            }
        })
        .join()
        .unwrap();
    }
}
