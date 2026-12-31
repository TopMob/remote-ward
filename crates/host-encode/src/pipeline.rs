use crate::{processor::Processor, InputFormat};
mod selection;
use crate::{
    session::Session, worker::Worker, EncodeError, EncoderFactory, FrameInfo, Output, Settings,
};
use core_protocol::{StreamSize, VideoCodec};
use selection::{Backend, Probe};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::{
    Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    },
    Dxgi::{
        Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        IDXGIDevice,
    },
};

const BASE_FACTORY_COOLDOWN: Duration = Duration::from_secs(2);
const MAX_FACTORY_COOLDOWN: Duration = Duration::from_secs(60);
const HEALTHY_RESET_AFTER: Duration = Duration::from_secs(10);

type FactoryKey = (Backend, usize, VideoCodec);

#[derive(Clone, Copy)]
struct FailureRecord {
    failures: u32,
    open_until: Instant,
    healthy_since: Option<Instant>,
}

#[derive(Clone, Default)]
struct FactoryBreaker {
    entries: Vec<(FactoryKey, FailureRecord)>,
}

impl FactoryBreaker {
    fn key(kind: Backend, factory: &Arc<dyn EncoderFactory>, codec: VideoCodec) -> FactoryKey {
        (kind, Arc::as_ptr(factory) as *const () as usize, codec)
    }

    fn ready_at(&self, key: FactoryKey, now: Instant) -> Option<Instant> {
        self.entries
            .iter()
            .find(|(k, _)| *k == key)
            .filter(|(_, record)| now < record.open_until)
            .map(|(_, record)| record.open_until)
    }

    fn record_failure(&mut self, key: FactoryKey, now: Instant) {
        let entry = match self.entries.iter_mut().find(|(k, _)| *k == key) {
            Some((_, record)) => record,
            None => {
                self.entries.push((
                    key,
                    FailureRecord {
                        failures: 0,
                        open_until: now,
                        healthy_since: None,
                    },
                ));
                &mut self.entries.last_mut().unwrap().1
            }
        };
        entry.failures = entry.failures.saturating_add(1);
        entry.healthy_since = None;
        let shift = entry.failures.saturating_sub(1).min(5);
        let cooldown = BASE_FACTORY_COOLDOWN
            .saturating_mul(1u32 << shift)
            .min(MAX_FACTORY_COOLDOWN);
        entry.open_until = now + cooldown;
    }

    fn record_success(&mut self, key: FactoryKey, now: Instant) {
        let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) else {
            return;
        };
        let since = *self.entries[pos].1.healthy_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= HEALTHY_RESET_AFTER {
            self.entries.swap_remove(pos);
        }
    }

    fn merge_from(&mut self, other: &Self, now: Instant) {
        for &(key, record) in &other.entries {
            if record.open_until <= now {
                continue;
            }
            if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
                if record.open_until > existing.open_until {
                    *existing = record;
                }
            } else {
                self.entries.push((key, record));
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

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

pub struct RetiredEncoder(Option<Execution>);

impl RetiredEncoder {
    fn from_execution(execution: Execution) -> Self {
        if let Execution::Worker(worker, _) | Execution::ScaledWorker(worker, _) = &execution {
            worker.retire();
        }
        Self(Some(execution))
    }
}

impl Drop for RetiredEncoder {
    fn drop(&mut self) {
        drop(self.0.take());
    }
}

#[derive(Default)]
struct Cadence {
    session: u64,
    fps: u32,
    next: u64,
}

impl Cadence {
    fn admit(&mut self, session: u64, fps: u32, timestamp_us: u64) -> bool {
        if fps == 0 {
            return false;
        }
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
    source_epoch: u64,
    factories: Vec<(Backend, Arc<dyn EncoderFactory>)>,
    breaker: FactoryBreaker,
    probe: Option<Arc<Probe>>,
    selected: Option<(Backend, Option<i64>)>,
    selected_factory: Option<FactoryKey>,
    // Field drop order is significant: `active` drops first so NVENC unregisters
    // all cached surfaces while `last_frame` and `source` (device) remain live.
    active: Option<(VideoCodec, Execution)>,
    last_frame: Option<(ID3D11Texture2D, ID3D11DeviceContext, bool)>,
    source: Option<(ID3D11Device, (u32, u32), bool)>,
    retry: Option<(VideoCodec, Instant)>,
    conversion_failures: u8,
    threaded: bool,
    native_nv12: bool,
}

impl Default for Pipeline {
    fn default() -> Self {
        let mut pipeline = Self::new(
            Box::new(crate::nvenc::NvencFactory),
            std::env::var("REMOTE_WARD_ENCODE_WORKER").as_deref() != Ok("0"),
        );
        use crate::MftFactory;
        pipeline.factories[0].0 = Backend::Nvenc;
        let mode = std::env::var("REMOTE_WARD_ENCODER");
        if matches!(mode.as_deref(), Ok("mft" | "software")) {
            pipeline.factories.clear();
        }
        if mode.as_deref() != Ok("nvenc") {
            if mode.as_deref() != Ok("software") {
                if std::env::var("REMOTE_WARD_MFT_D3D11").as_deref() == Ok("1") {
                    pipeline
                        .factories
                        .push((Backend::Dxgi, Arc::new(MftFactory::Dxgi)));
                }
                pipeline
                    .factories
                    .push((Backend::Hardware, Arc::new(MftFactory::Hardware)));
            }
            pipeline
                .factories
                .push((Backend::Software, Arc::new(MftFactory::Software)));
        }
        pipeline.native_nv12 = true;
        pipeline
    }
}

impl Pipeline {
    pub fn new(factory: Box<dyn EncoderFactory>, threaded: bool) -> Self {
        Self {
            cadence: Cadence::default(),
            limit: StreamSize::Native,
            source_epoch: 0,
            factories: vec![(Backend::Custom, factory.into())],
            breaker: FactoryBreaker::default(),
            probe: None,
            selected: None,
            selected_factory: None,
            active: None,
            last_frame: None,
            source: None,
            retry: None,
            conversion_failures: 0,
            threaded,
            native_nv12: false,
        }
    }
    pub fn add_fallback(&mut self, factory: Box<dyn EncoderFactory>) {
        self.factories.push((Backend::Custom, factory.into()));
    }
    pub fn is_threaded(&self) -> bool {
        self.threaded
    }
    pub fn uses_worker(&self) -> bool {
        matches!(
            self.active,
            Some((_, Execution::Worker(..) | Execution::ScaledWorker(..)))
        )
    }
    pub fn has_last_frame(&self) -> bool {
        self.last_frame.as_ref().is_some_and(|(_, _, ready)| *ready)
    }

    pub fn admit(&mut self, session: u64, fps: u32, timestamp_us: u64) -> bool {
        self.cadence.admit(session, fps, timestamp_us)
    }

    pub fn idle_take(&mut self) -> Option<RetiredEncoder> {
        self.selected = None;
        self.selected_factory = None;
        self.cadence = Cadence::default();
        self.retry = None;
        self.conversion_failures = 0;
        self.active
            .take()
            .map(|(_, execution)| RetiredEncoder::from_execution(execution))
    }

    pub fn idle(&mut self) {
        drop(self.idle_take());
    }
    pub fn reset(&mut self) {
        if let Some(probe) = self.probe.take() {
            probe.invalidate();
        }
        self.idle();
        self.breaker.clear();
        self.source_epoch = self.source_epoch.wrapping_add(1);
        self.last_frame = None;
        self.source = None;
    }
    pub fn candidate(&self, limit: StreamSize) -> Self {
        if let Some(probe) = &self.probe {
            probe.cancel();
        }
        Self {
            probe: self.probe.clone(),
            selected: None,
            selected_factory: None,
            cadence: Cadence::default(),
            source_epoch: self.source_epoch,
            factories: self.factories.clone(),
            breaker: self.breaker.clone(),
            source: self.source.clone(),
            limit,
            active: None,
            last_frame: None,
            retry: None,
            conversion_failures: 0,
            threaded: self.threaded,
            native_nv12: self.native_nv12,
        }
    }

    pub fn install(&mut self, candidate: &mut Self) -> bool {
        self.install_after(candidate, || Ok::<_, std::convert::Infallible>(()))
            .unwrap()
    }

    pub fn install_after<E>(
        &mut self,
        candidate: &mut Self,
        accept: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        if self.source_epoch != candidate.source_epoch
            || self.source != candidate.source
            || candidate.active.is_none()
        {
            return Ok(false);
        }
        accept()?;
        if let Some((_, Execution::Worker(worker, _) | Execution::ScaledWorker(worker, _))) =
            &self.active
        {
            worker.retire();
        }
        std::mem::swap(&mut self.active, &mut candidate.active);
        std::mem::swap(&mut self.selected, &mut candidate.selected);
        std::mem::swap(&mut self.selected_factory, &mut candidate.selected_factory);
        self.breaker.merge_from(&candidate.breaker, Instant::now());
        self.limit = candidate.limit;
        self.conversion_failures = 0;
        self.retry = None;
        self.cadence = Cadence::default();
        Ok(true)
    }

    pub fn limit(&self) -> StreamSize {
        self.limit
    }

    pub fn set_limit(&mut self, limit: StreamSize) {
        if self.limit != limit {
            self.idle();
            self.breaker.clear();
            self.limit = limit;
        }
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|(_, size, _)| *size)
    }
    pub fn codec(&self) -> Option<VideoCodec> {
        self.active.as_ref().map(|(codec, _)| *codec)
    }
    pub fn resumable_codec(&self) -> Option<VideoCodec> {
        if self.conversion_failures != 0 {
            return None;
        }
        let (codec, execution) = self.active.as_ref()?;
        match execution {
            Execution::Worker(worker, _) | Execution::ScaledWorker(worker, _) => {
                worker.can_resume().then_some(*codec)
            }
            Execution::Direct(session) | Execution::Scaled(session, _) => {
                session.can_resume().then_some(*codec)
            }
        }
    }
    /// Invalidate registrations and queued surfaces on every device or mode change.
    pub fn bind(&mut self, frame: &CaptureFrame<'_>) -> Result<bool, EncodeError> {
        let changed = self.ensure_source(frame)?;
        if changed {
            self.retain(frame);
        }
        Ok(changed)
    }

    pub fn ensure_source(&mut self, frame: &CaptureFrame<'_>) -> Result<bool, EncodeError> {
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
            self.reset();
            return Err(EncodeError::Unsupported(
                "expected a single BGRA8 desktop surface",
            ));
        }
        if unsafe { frame.texture.GetDevice()? }.as_raw() != frame.device.as_raw() {
            self.reset();
            return Err(EncodeError::DeviceLost);
        }
        if self.source.as_ref().is_some_and(|(d, size, reusable)| {
            d.as_raw() == frame.device.as_raw()
                && *size == frame.size
                && *reusable == frame.reusable
        }) {
            return Ok(false);
        }
        self.reset();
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
        let (snapshot, ctx) = create_snapshot_surface(frame.device, frame.size)?;
        self.source = Some((frame.device.clone(), frame.size, frame.reusable));
        self.last_frame = Some((snapshot, ctx, false));
        Ok(true)
    }

    /// Snapshot the current capture texture into the owned GPU surface so static
    /// desktops can still satisfy startup and recovery refresh requests.
    pub fn retain(&mut self, frame: &CaptureFrame<'_>) {
        if let Some((snapshot, ctx, ready)) = &mut self.last_frame {
            // SAFETY: `bind` verified `frame.texture` matches the bound device and size.
            unsafe {
                ctx.CopyResource(&*snapshot, frame.texture);
            }
            *ready = true;
        }
    }

    pub fn prepare(&mut self, settings: Settings) -> Result<(), EncodeError> {
        self.prepare_while(settings, || true)
    }

    pub fn prepare_while(
        &mut self,
        settings: Settings,
        current: impl Fn() -> bool,
    ) -> Result<(), EncodeError> {
        if !current() {
            return Err(EncodeError::Busy);
        }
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
        if let Some(probe) = &self.probe {
            probe.cancel();
        }
        self.active = None;
        self.selected = None;
        self.selected_factory = None;
        self.conversion_failures = 0;
        let dst = self.limit.fit(*size);
        let processor = if self.native_nv12 || dst != *size {
            match Processor::new(device, *size, dst, settings.fps) {
                Ok(p) => Some(p),
                Err(err) => {
                    if matches!(err, EncodeError::DeviceLost) {
                        self.reset();
                    } else {
                        if let Some(probe) = &self.probe {
                            probe.invalidate();
                        }
                        self.retry =
                            Some((settings.codec, Instant::now() + Duration::from_secs(2)));
                    }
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
        let now = Instant::now();
        let mut eligible = 0usize;
        let mut earliest_ready: Option<Instant> = None;
        let mut device_lost = false;
        let mut failure = EncodeError::EncoderNotFound(settings.codec);
        let mut backend = None;
        for (kind, factory) in &self.factories {
            if !current() {
                failure = EncodeError::Busy;
                break;
            }
            let key = FactoryBreaker::key(*kind, factory, settings.codec);
            if let Some(until) = self.breaker.ready_at(key, now) {
                earliest_ready = Some(earliest_ready.map_or(until, |prev| prev.min(until)));
                tracing::debug!(
                    ?kind,
                    ?format,
                    remaining_ms = until.saturating_duration_since(now).as_millis() as u64,
                    "skipping encoder candidate in cooldown"
                );
                continue;
            }
            eligible += 1;
            let candidate = factory
                .open(device, dst, format, settings)
                .and_then(|mut encoder| {
                    if !current() {
                        return Err(EncodeError::Busy);
                    }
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
                    let force_idr = settings.codec == VideoCodec::HEVC
                        && matches!(kind, Backend::Hardware | Backend::Dxgi);
                    for _ in 0..=usize::from(force_idr) {
                        if !current() {
                            return Err(EncodeError::Busy);
                        }
                        probe.clear();
                        let (keyframe, _) =
                            encoder.encode(surface, true, processor.is_some(), &mut probe)?;
                        if !keyframe
                            || probe.is_empty()
                            || (*kind != Backend::Custom
                                && !crate::nvenc::has_refresh_headers(settings.codec, &probe))
                        {
                            return Err(EncodeError::Unsupported("incomplete encoder refresh"));
                        }
                    }
                    Ok(encoder)
                });
            match candidate {
                Ok(_) if !current() => {
                    failure = EncodeError::Busy;
                    break;
                }
                Ok(encoder) => {
                    let identity = (*kind, encoder.adapter_luid());
                    self.selected = Some(identity);
                    self.selected_factory = Some(key);
                    if let Some(probe) = &self.probe {
                        probe.verify(device, *size, dst, *reusable, settings, identity);
                    }
                    backend = Some(encoder);
                    break;
                }
                Err(EncodeError::DeviceLost) => {
                    device_lost = true;
                    break;
                }
                Err(error) => {
                    if !matches!(error, EncodeError::Busy) && current() {
                        self.breaker.record_failure(key, now);
                    }
                    if let Some(probe) = &self.probe {
                        probe.reject(*kind, &error);
                    }
                    tracing::debug!(?kind, ?format, %error, "encoder candidate unavailable");
                    failure = error;
                }
            }
        }
        if device_lost {
            self.reset();
            return Err(EncodeError::DeviceLost);
        }
        let Some(backend) = backend else {
            if eligible == 0 {
                if let Some(until) = earliest_ready {
                    self.retry = Some((settings.codec, until));
                    return Err(EncodeError::Busy);
                }
            }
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

    fn handle_submit_result(&mut self, codec: VideoCodec, result: &Result<(), EncodeError>) {
        match result {
            Ok(()) => {
                self.conversion_failures = 0;
                if let Some(key) = self.selected_factory {
                    self.breaker.record_success(key, Instant::now());
                }
            }
            Err(EncodeError::Busy) => {}
            Err(EncodeError::Conversion(_)) => {
                if let Some((device, _, _)) = &self.source {
                    // SAFETY: The bound device remains alive while checking its removal status.
                    if unsafe { device.GetDeviceRemovedReason() }.is_err() {
                        self.reset();
                        return;
                    }
                }
                self.conversion_failures += 1;
                if self.conversion_failures >= 3 {
                    self.idle();
                    self.retry = Some((codec, Instant::now() + Duration::from_millis(250)));
                }
            }
            Err(EncodeError::DeviceLost) => {
                self.reset();
            }
            Err(_) => {
                if let Some(key) = self.selected_factory.take() {
                    self.breaker.record_failure(key, Instant::now());
                }
                if let Some(probe) = &self.probe {
                    probe.invalidate();
                }
                self.active = None;
                self.selected = None;
                self.retry = Some((codec, Instant::now() + Duration::from_millis(250)));
            }
        }
    }

    pub fn submit(
        &mut self,
        frame: &CaptureFrame<'_>,
        info: FrameInfo,
        output: &Output,
    ) -> Result<(), EncodeError> {
        self.ensure_source(frame)?;
        self.retain(frame);
        self.submit_frame(Some(frame), info, output)
    }

    /// Re-encode the most recently captured GPU frame when the desktop is static
    /// so startup and recovery refresh requests complete without waiting for DWM updates.
    pub fn resubmit_last(&mut self, info: FrameInfo, output: &Output) -> Result<(), EncodeError> {
        if !self.has_last_frame() {
            return Err(EncodeError::Busy);
        }
        self.submit_frame(None, info, output)
    }

    fn submit_frame(
        &mut self,
        live: Option<&CaptureFrame<'_>>,
        info: FrameInfo,
        output: &Output,
    ) -> Result<(), EncodeError> {
        self.prepare(info.settings)?;
        let Some((_, execution)) = self.active.as_mut() else {
            return Err(EncodeError::DeviceLost);
        };
        let snapshot = self
            .last_frame
            .as_ref()
            .and_then(|(tex, _, ready)| ready.then_some(tex));
        let (input, reusable) = match live {
            Some(frame) => (frame.texture, frame.reusable),
            None => (
                snapshot.ok_or(EncodeError::DeviceLost)?,
                self.source.as_ref().ok_or(EncodeError::DeviceLost)?.2,
            ),
        };
        let convert = |processor: &Processor, target: &ID3D11Texture2D| {
            let result = match snapshot {
                Some(texture) => processor.convert_into_cached(texture, target),
                None if reusable => processor.convert_into_cached(input, target),
                None => processor.convert_into(input, target),
            };
            result.map_err(conversion_error)
        };
        let result = match execution {
            Execution::ScaledWorker(worker, processor) => {
                worker.submit(info, output.clone(), |owned| {
                    convert(processor, owned)?;
                    processor.flush();
                    Ok(())
                })
            }
            Execution::Scaled(session, processor) => convert(processor, processor.output())
                .and_then(|()| session.process(processor.output(), true, info, output)),
            Execution::Direct(session) => session.process(input, reusable, info, output),
            Execution::Worker(worker, context) => worker.submit(info, output.clone(), |owned| {
                // SAFETY: Same protected immediate context, device, dimensions and BGRA format.
                // Copy and flush before handing the owned slot to the worker thread.
                unsafe {
                    context.CopyResource(owned, input);
                    context.Flush();
                }
                Ok(())
            }),
        };
        self.handle_submit_result(info.settings.codec, &result);
        result
    }
}

fn conversion_error(error: EncodeError) -> EncodeError {
    match error {
        EncodeError::DeviceLost | EncodeError::Busy => error,
        _ => EncodeError::Conversion(Box::new(error)),
    }
}

fn create_snapshot_surface(
    device: &ID3D11Device,
    size: (u32, u32),
) -> Result<(ID3D11Texture2D, ID3D11DeviceContext), EncodeError> {
    let context = unsafe { device.GetImmediateContext()? };
    Ok((crate::processor::video_input(device, size)?, context))
}

fn worker_surfaces(
    device: &ID3D11Device,
    (width, height): (u32, u32),
) -> Result<(ID3D11DeviceContext, [ID3D11Texture2D; 2]), EncodeError> {
    let context = unsafe { device.GetImmediateContext()? };
    let protection = context.cast::<ID3D11Multithread>()?;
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

    #[test]
    fn default_pipeline_enables_worker_mode() {
        if std::env::var("REMOTE_WARD_ENCODE_WORKER").as_deref() != Ok("0") {
            assert!(super::Pipeline::default().is_threaded());
        }
    }

    #[test]
    fn static_desktop_resubmit_reencodes_retained_frame_via_worker() {
        use super::{CaptureFrame, Pipeline};
        use crate::{
            EncodeError, Encoder, EncoderFactory, FrameInfo, InputFormat, Output, Settings,
        };
        use core_protocol::{StreamSize, VideoCodec};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;
        use windows::core::Interface;
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        };

        struct WarpReadbackFactory;
        struct WarpReadback {
            ctx: ID3D11DeviceContext,
            staging: ID3D11Texture2D,
        }
        impl EncoderFactory for WarpReadbackFactory {
            fn open(
                &self,
                device: &ID3D11Device,
                size: (u32, u32),
                _: InputFormat,
                _: Settings,
            ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
                let mut staging = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                };
                unsafe {
                    device.CreateTexture2D(&desc, None, Some(&mut staging))?;
                }
                let ctx = unsafe { device.GetImmediateContext()? };
                Ok(Box::new(WarpReadback {
                    ctx,
                    staging: staging.unwrap(),
                }))
            }
        }
        impl Encoder<ID3D11Texture2D> for WarpReadback {
            fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
                Ok(())
            }
            fn encode(
                &mut self,
                input: &ID3D11Texture2D,
                refresh: bool,
                _: bool,
                bytes: &mut Vec<u8>,
            ) -> Result<(bool, u64), EncodeError> {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe {
                    self.ctx.CopyResource(&self.staging, input);
                    self.ctx
                        .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                    let px = std::ptr::read_unaligned(mapped.pData.cast::<[u8; 4]>());
                    self.ctx.Unmap(&self.staging, 0);
                    bytes.extend_from_slice(&px);
                }
                Ok((refresh, 0))
            }
        }

        let (w, h) = (64u32, 64u32);
        let mut dev = None;
        let mut ctx = None;
        let mut tex = None;
        let pixels = vec![0xA5u8; (w * h * 4) as usize];
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            ..Default::default()
        };
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .unwrap();
            let dev = dev.as_ref().unwrap();
            let mt = ctx.as_ref().unwrap().cast::<ID3D11Multithread>().unwrap();
            let _ = mt.SetMultithreadProtected(true);
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                Some(&init),
                Some(&mut tex),
            )
            .unwrap();
        }
        let dev = dev.unwrap();
        let tex = tex.unwrap();

        let mut pipeline = Pipeline::new(Box::new(WarpReadbackFactory), true);
        let frame = CaptureFrame {
            texture: &tex,
            device: &dev,
            size: (w, h),
            reusable: true,
        };
        assert!(pipeline.ensure_source(&frame).unwrap());
        assert!(!pipeline.has_last_frame());
        pipeline.reset();
        // Only bind (simulating an idle static desktop before a client connects).
        assert!(pipeline.bind(&frame).unwrap());
        assert!(pipeline.has_last_frame());

        let (tx, rx) = mpsc::sync_channel(1);
        let output: Output = Arc::new(move |u| {
            tx.send((u.session_id, u.keyframe, u.bytes.to_vec()))
                .is_ok()
        });
        let info = FrameInfo {
            session_id: 7,
            timestamp_us: 1000,
            refresh: true,
            settings: Settings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_kbps: 10_000,
            },
        };
        // Re-encode without any new capture callback arriving.
        pipeline.resubmit_last(info, &output).unwrap();
        assert!(pipeline.uses_worker());
        let (session, keyframe, bytes) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(session, 7);
        assert!(keyframe);
        assert_eq!(bytes, vec![0xA5, 0xA5, 0xA5, 0xA5]);

        // Last change arrives between FPS deadlines. The capture source may
        // be recycled immediately, so the deferred encode must use our copy.
        assert!(pipeline.admit(7, 15, 0));
        assert!(!pipeline.admit(7, 15, 16_666));
        let ctx = ctx.unwrap();
        let mut failed = pipeline.candidate(StreamSize::Native);
        failed.factories.clear();
        let probe = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            assert!(failed.prepare(info.settings).is_err());
        });
        let change = vec![0x3Cu8; pixels.len()];
        unsafe {
            ctx.UpdateSubresource(&tex, 0, None, change.as_ptr().cast(), w * 4, 0);
        }
        pipeline.retain(&frame);
        probe.join().unwrap();
        unsafe {
            ctx.UpdateSubresource(&tex, 0, None, pixels.as_ptr().cast(), w * 4, 0);
        }
        pipeline
            .resubmit_last(
                FrameInfo {
                    timestamp_us: 100_000,
                    refresh: false,
                    ..info
                },
                &output,
            )
            .unwrap();
        let (session, keyframe, bytes) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(session, 7);
        assert!(!keyframe);
        assert_eq!(bytes, vec![0x3C; 4]);
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while pipeline.resumable_codec().is_none() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pipeline.resumable_codec(), Some(VideoCodec::H264));
        let factories = std::mem::take(&mut pipeline.factories);
        pipeline
            .resubmit_last(
                FrameInfo {
                    session_id: 8,
                    timestamp_us: 200_000,
                    refresh: true,
                    ..info
                },
                &output,
            )
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            (8, true, vec![0x3C; 4])
        );
        pipeline.factories = factories;
        let mut stale = pipeline.candidate(StreamSize::Native);
        stale.prepare(info.settings).unwrap();
        pipeline.reset();
        assert!(pipeline.resumable_codec().is_none());
        pipeline.bind(&frame).unwrap();
        assert!(!pipeline.install(&mut stale));
    }

    #[test]
    fn zero_fps_never_locks_cadence_out() {
        let mut gate = Cadence::default();
        assert!(!gate.admit(1, 0, 0));
        assert!(!gate.admit(1, 0, 1_000_000));
        assert!(gate.admit(1, 60, 1_000_000));
    }

    #[test]
    fn factory_breaker_backs_off_and_resets_after_sustained_health() {
        use super::{
            Backend, FactoryBreaker, BASE_FACTORY_COOLDOWN, HEALTHY_RESET_AFTER,
            MAX_FACTORY_COOLDOWN,
        };
        use crate::{EncodeError, Encoder, EncoderFactory, InputFormat, Settings};
        use core_protocol::VideoCodec;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

        struct Dummy;
        impl EncoderFactory for Dummy {
            fn open(
                &self,
                _: &ID3D11Device,
                _: (u32, u32),
                _: InputFormat,
                _: Settings,
            ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
                unreachable!()
            }
        }

        let factory: Arc<dyn EncoderFactory> = Arc::new(Dummy);
        let key = FactoryBreaker::key(Backend::Custom, &factory, VideoCodec::H264);
        let mut breaker = FactoryBreaker::default();
        let t0 = Instant::now();

        breaker.record_failure(key, t0);
        assert_eq!(breaker.ready_at(key, t0), Some(t0 + BASE_FACTORY_COOLDOWN));
        assert_eq!(breaker.ready_at(key, t0 + BASE_FACTORY_COOLDOWN), None);

        // Escalates exponentially up to the cap.
        breaker.record_failure(key, t0);
        assert_eq!(
            breaker.ready_at(key, t0),
            Some(t0 + BASE_FACTORY_COOLDOWN * 2)
        );
        for _ in 0..8 {
            breaker.record_failure(key, t0);
        }
        assert_eq!(breaker.ready_at(key, t0), Some(t0 + MAX_FACTORY_COOLDOWN));

        // A single success does not clear backoff until sustained health elapses.
        let healthy = t0 + MAX_FACTORY_COOLDOWN;
        breaker.record_success(key, healthy);
        breaker.record_failure(key, healthy + Duration::from_secs(1));
        assert_eq!(
            breaker.ready_at(key, healthy + Duration::from_secs(1)),
            Some(healthy + Duration::from_secs(1) + MAX_FACTORY_COOLDOWN)
        );

        let recovered = healthy + Duration::from_secs(2) + MAX_FACTORY_COOLDOWN;
        breaker.record_success(key, recovered);
        breaker.record_success(key, recovered + HEALTHY_RESET_AFTER);
        // Recovered entry cleared in parent must not be revived from a stale clone,
        // while an active cooldown from the candidate must still be merged.
        let mut stale = breaker.clone();
        let active_key = FactoryBreaker::key(Backend::Hardware, &factory, VideoCodec::HEVC);
        stale.record_failure(key, t0);
        let merge_time = t0 + BASE_FACTORY_COOLDOWN + Duration::from_secs(1);
        stale.record_failure(active_key, merge_time);
        breaker.record_failure(key, t0);
        breaker.record_success(key, t0 + BASE_FACTORY_COOLDOWN);
        breaker.record_success(key, t0 + BASE_FACTORY_COOLDOWN + HEALTHY_RESET_AFTER);
        breaker.merge_from(&stale, merge_time);
        assert!(!breaker.entries.iter().any(|(k, _)| *k == key));
        assert_eq!(
            breaker.ready_at(active_key, merge_time),
            Some(merge_time + BASE_FACTORY_COOLDOWN)
        );
    }

    #[test]
    fn runtime_failure_blacklists_primary_and_device_loss_resets_source() {
        use super::{CaptureFrame, Pipeline};
        use crate::{
            EncodeError, Encoder, EncoderFactory, FrameInfo, InputFormat, Output, Settings,
        };
        use core_protocol::VideoCodec;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::Duration;
        use windows::core::Interface;
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        };

        struct ScriptedFactory {
            opens: Arc<AtomicUsize>,
            fail_after_preflight: Option<fn() -> EncodeError>,
        }
        struct ScriptedEncoder {
            calls: usize,
            fail_after_preflight: Option<fn() -> EncodeError>,
        }
        impl EncoderFactory for ScriptedFactory {
            fn open(
                &self,
                _: &ID3D11Device,
                _: (u32, u32),
                _: InputFormat,
                _: Settings,
            ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
                self.opens.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(ScriptedEncoder {
                    calls: 0,
                    fail_after_preflight: self.fail_after_preflight,
                }))
            }
        }
        impl Encoder<ID3D11Texture2D> for ScriptedEncoder {
            fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
                Ok(())
            }
            fn encode(
                &mut self,
                _: &ID3D11Texture2D,
                refresh: bool,
                _: bool,
                bytes: &mut Vec<u8>,
            ) -> Result<(bool, u64), EncodeError> {
                self.calls += 1;
                if self.calls > 1 {
                    if let Some(make_err) = self.fail_after_preflight {
                        return Err(make_err());
                    }
                }
                bytes.push(1);
                Ok((refresh, 0))
            }
        }

        let (w, h) = (64u32, 64u32);
        let mut dev = None;
        let mut ctx = None;
        let mut tex = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .unwrap();
            let dev = dev.as_ref().unwrap();
            let mt = ctx.as_ref().unwrap().cast::<ID3D11Multithread>().unwrap();
            let _ = mt.SetMultithreadProtected(true);
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                None,
                Some(&mut tex),
            )
            .unwrap();
        }
        let dev = dev.unwrap();
        let tex = tex.unwrap();
        let frame = CaptureFrame {
            texture: &tex,
            device: &dev,
            size: (w, h),
            reusable: false,
        };
        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 5_000,
        };
        let info = FrameInfo {
            session_id: 1,
            timestamp_us: 0,
            refresh: true,
            settings,
        };
        let output: Output = Arc::new(|_| true);

        // Runtime failure puts the primary factory in cooldown so retry falls back.
        let primary_opens = Arc::new(AtomicUsize::new(0));
        let fallback_opens = Arc::new(AtomicUsize::new(0));
        let mut pipeline = Pipeline::new(
            Box::new(ScriptedFactory {
                opens: primary_opens.clone(),
                fail_after_preflight: Some(|| EncodeError::ProcessOutputFailed("failed".into())),
            }),
            false,
        );
        pipeline.add_fallback(Box::new(ScriptedFactory {
            opens: fallback_opens.clone(),
            fail_after_preflight: None,
        }));
        pipeline.bind(&frame).unwrap();
        assert!(matches!(
            pipeline.submit(&frame, info, &output),
            Err(EncodeError::ProcessOutputFailed(_))
        ));
        assert_eq!(primary_opens.load(Ordering::Relaxed), 1);
        assert_eq!(fallback_opens.load(Ordering::Relaxed), 0);
        // Simulate expiry of the 250ms retry timer while primary remains in 2s cooldown.
        pipeline.retry = Some((
            settings.codec,
            std::time::Instant::now() - Duration::from_millis(1),
        ));
        pipeline.submit(&frame, info, &output).unwrap();
        assert_eq!(primary_opens.load(Ordering::Relaxed), 1);
        assert_eq!(fallback_opens.load(Ordering::Relaxed), 1);

        let key = pipeline.selected_factory.unwrap();
        let invalid = windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG);
        let failure = super::conversion_error(EncodeError::Windows(invalid));
        assert!(matches!(failure, EncodeError::Conversion(_)));
        pipeline.handle_submit_result(settings.codec, &Err(failure));
        assert_eq!(pipeline.selected_factory, Some(key));
        assert!(pipeline.retry.is_none());
        assert!(pipeline
            .breaker
            .ready_at(key, std::time::Instant::now())
            .is_none());
        pipeline.resubmit_last(info, &output).unwrap();
        assert_eq!(fallback_opens.load(Ordering::Relaxed), 1);
        assert!(matches!(
            super::conversion_error(EncodeError::DeviceLost),
            EncodeError::DeviceLost
        ));

        assert_eq!(pipeline.conversion_failures, 0);
        for _ in 0..3 {
            let failure = super::conversion_error(EncodeError::Unsupported("conversion failed"));
            pipeline.handle_submit_result(settings.codec, &Err(failure));
        }
        assert!(pipeline.codec().is_none());
        assert!(pipeline.retry.is_some());
        assert!(pipeline.has_last_frame());
        assert!(pipeline
            .breaker
            .ready_at(key, std::time::Instant::now())
            .is_none());
        pipeline.retry = None;
        pipeline.resubmit_last(info, &output).unwrap();
        assert_eq!(fallback_opens.load(Ordering::Relaxed), 2);

        // Single-factory runtime failure stays backed off instead of reopening at 250ms.
        let solo_opens = Arc::new(AtomicUsize::new(0));
        let mut solo = Pipeline::new(
            Box::new(ScriptedFactory {
                opens: solo_opens.clone(),
                fail_after_preflight: Some(|| EncodeError::ProcessOutputFailed("failed".into())),
            }),
            false,
        );
        solo.bind(&frame).unwrap();
        assert!(solo.submit(&frame, info, &output).is_err());
        solo.retry = Some((
            settings.codec,
            std::time::Instant::now() - Duration::from_millis(1),
        ));
        assert!(matches!(solo.prepare(settings), Err(EncodeError::Busy)));
        assert_eq!(solo_opens.load(Ordering::Relaxed), 1);

        // Backend DeviceLost resets source and retained snapshot.
        let mut losing = Pipeline::new(
            Box::new(ScriptedFactory {
                opens: Arc::new(AtomicUsize::new(0)),
                fail_after_preflight: Some(|| EncodeError::DeviceLost),
            }),
            false,
        );
        losing.bind(&frame).unwrap();
        assert!(losing.has_last_frame());
        assert!(matches!(
            losing.submit(&frame, info, &output),
            Err(EncodeError::DeviceLost)
        ));
        assert!(!losing.has_last_frame());
        assert_eq!(losing.dimensions(), None);
        assert_eq!(losing.codec(), None);

        // DeviceLost during prepare_while stops immediately without opening fallbacks.
        struct OpenFailDeviceLost(Arc<AtomicUsize>);
        impl EncoderFactory for OpenFailDeviceLost {
            fn open(
                &self,
                _: &ID3D11Device,
                _: (u32, u32),
                _: InputFormat,
                _: Settings,
            ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(EncodeError::DeviceLost)
            }
        }
        let first_opens = Arc::new(AtomicUsize::new(0));
        let second_opens = Arc::new(AtomicUsize::new(0));
        let mut lost_on_open =
            Pipeline::new(Box::new(OpenFailDeviceLost(first_opens.clone())), false);
        lost_on_open.add_fallback(Box::new(ScriptedFactory {
            opens: second_opens.clone(),
            fail_after_preflight: None,
        }));
        lost_on_open.bind(&frame).unwrap();
        assert!(matches!(
            lost_on_open.prepare(settings),
            Err(EncodeError::DeviceLost)
        ));
        assert_eq!(first_opens.load(Ordering::Relaxed), 1);
        assert_eq!(second_opens.load(Ordering::Relaxed), 0);
        assert!(!lost_on_open.has_last_frame());
        assert_eq!(lost_on_open.dimensions(), None);
    }

    #[test]
    fn idle_take_clears_state_and_defers_drop_until_retired_drops() {
        use super::{CaptureFrame, Pipeline, RetiredEncoder};
        use crate::{
            EncodeError, Encoder, EncoderFactory, FrameInfo, InputFormat, Output, Settings,
        };
        use core_protocol::VideoCodec;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use windows::core::Interface;
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        };

        struct CountingFactory(Arc<AtomicUsize>);
        struct CountingEncoder(Arc<AtomicUsize>);
        impl EncoderFactory for CountingFactory {
            fn open(
                &self,
                _: &ID3D11Device,
                _: (u32, u32),
                _: InputFormat,
                _: Settings,
            ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
                self.0.fetch_add(1, Ordering::AcqRel);
                Ok(Box::new(CountingEncoder(Arc::clone(&self.0))))
            }
        }
        impl Encoder<ID3D11Texture2D> for CountingEncoder {
            fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
                Ok(())
            }
            fn encode(
                &mut self,
                _: &ID3D11Texture2D,
                refresh: bool,
                _: bool,
                bytes: &mut Vec<u8>,
            ) -> Result<(bool, u64), EncodeError> {
                bytes.push(1);
                Ok((refresh, 0))
            }
        }
        impl Drop for CountingEncoder {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        let mut dev = None;
        let mut ctx = None;
        let mut tex = None;
        // SAFETY: Creates an isolated WARP device and BGRA surface for pipeline testing.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .unwrap();
            let dev = dev.as_ref().unwrap();
            let mt = ctx.as_ref().unwrap().cast::<ID3D11Multithread>().unwrap();
            let _ = mt.SetMultithreadProtected(true);
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 64,
                    Height: 64,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                None,
                Some(&mut tex),
            )
            .unwrap();
        }
        let dev = dev.unwrap();
        let tex = tex.unwrap();
        let frame = CaptureFrame {
            texture: &tex,
            device: &dev,
            size: (64, 64),
            reusable: true,
        };
        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 5_000,
        };
        let info = FrameInfo {
            session_id: 1,
            timestamp_us: 0,
            refresh: true,
            settings,
        };
        let output: Output = Arc::new(|_| true);

        let live = Arc::new(AtomicUsize::new(0));
        let mut pipeline = Pipeline::new(Box::new(CountingFactory(Arc::clone(&live))), true);
        assert!(pipeline.idle_take().is_none());
        pipeline.bind(&frame).unwrap();
        pipeline.submit(&frame, info, &output).unwrap();
        assert_eq!(live.load(Ordering::Acquire), 1);
        assert_eq!(pipeline.codec(), Some(VideoCodec::H264));

        pipeline.retry = Some((
            VideoCodec::H264,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        ));
        let retired = pipeline
            .idle_take()
            .expect("active encoder should be taken");
        fn assert_retired_send(_: &(impl Send + 'static)) {}
        let retired_type: &RetiredEncoder = &retired;
        assert_retired_send(retired_type);
        assert_eq!(pipeline.codec(), None);
        assert!(pipeline.selected.is_none());
        assert!(pipeline.selected_factory.is_none());
        assert!(pipeline.retry.is_none());
        assert_eq!(pipeline.cadence.session, 0);
        assert_eq!(pipeline.cadence.fps, 0);
        assert_eq!(pipeline.dimensions(), Some((64, 64)));
        assert_eq!(live.load(Ordering::Acquire), 1);
        assert!(pipeline.idle_take().is_none());

        drop(retired);
        assert_eq!(live.load(Ordering::Acquire), 0);
    }
}
