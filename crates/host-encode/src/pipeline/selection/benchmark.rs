use super::*;
use std::sync::mpsc;
use windows::Win32::Graphics::Direct3D11::D3D11_BOX;

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RUN: Duration = Duration::from_secs(45);

impl Pipeline {
    pub fn start_encoder_probe(
        &mut self,
        limit: StreamSize,
        settings: Settings,
    ) -> Result<(), EncodeError> {
        if self.active.is_some() || self.probe.is_some() {
            return Err(EncodeError::Busy);
        }
        if !self.native_nv12
            || self.source.is_none()
            || !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&settings.fps)
            || !(1..=core_protocol::MAX_VIDEO_KBPS).contains(&settings.bitrate_kbps)
        {
            return Err(EncodeError::Unsupported("invalid encoder probe profile"));
        }
        let candidate = self.candidate(limit);
        let probe = Arc::new(Probe::default());
        let task = probe.clone();
        std::thread::Builder::new().name("encoder-comparison".into()).spawn(move || {
            match compare(&candidate, settings, &task, |_| {}) {
                Ok(choice) if task.publish(choice) => {
                    tracing::info!(profile=?choice.profile, measured=?choice.best.backend,
                        fallback=?choice.fallback, meets_budget=choice.best.timing.cost(settings.fps) <= 1.0,
                        cached=task.cached.lock().unwrap().is_some(), "encoder recommendation only; Auto unchanged");
                }
                Ok(_) => tracing::info!("encoder comparison cancelled"),
                Err(error) => tracing::warn!(%error, "no encoder recommendation"),
            }
        }).map_err(EncodeError::WorkerStart)?;
        self.probe = Some(probe);
        Ok(())
    }
}

fn check(probe: &Probe, start: Instant) -> Result<(), EncodeError> {
    if probe.cancelled.load(Ordering::Acquire) {
        return Err(EncodeError::Unsupported("encoder comparison cancelled"));
    }
    if start.elapsed() >= MAX_RUN {
        return Err(EncodeError::Timeout("encoder comparison"));
    }
    Ok(())
}

pub(super) fn compare(
    base: &Pipeline,
    settings: Settings,
    probe: &Probe,
    mut report: impl FnMut(Trial),
) -> Result<Choice, EncodeError> {
    let start = Instant::now();
    let (device, size, wgc) = base.source.as_ref().ok_or(EncodeError::DeviceLost)?;
    let profile = Profile::new(device, *size, base.limit.fit(*size), *wgc, settings);
    let mut trials = Vec::new();
    for (backend, factory) in &base.factories {
        check(probe, start)?;
        if settings.codec == VideoCodec::HEVC && *backend == Backend::Software {
            tracing::info!(?backend, "skipping H.264-only encoder");
            continue;
        }
        let mut candidate = base.candidate(base.limit);
        candidate.factories = vec![(*backend, factory.clone())];
        let pattern = Pattern::new(device, *size)?;
        let frame = CaptureFrame {
            texture: &pattern.texture,
            device,
            size: *size,
            reusable: *wgc,
        };
        candidate.source = None;
        candidate.ensure_source(&frame)?;
        check(probe, start)?;
        let opening = Instant::now();
        if let Err(error) = candidate.prepare_while(settings, || check(probe, start).is_ok()) {
            check(probe, start)?;
            tracing::info!(?backend, %error, "encoder probe rejected");
            if matches!(
                error,
                EncodeError::DeviceLost
                    | EncodeError::Busy
                    | EncodeError::Timeout(_)
                    | EncodeError::WorkerStopped
            ) {
                return Err(error);
            }
            continue;
        }
        let cold = opening.elapsed();
        let target = Target::identify(device, candidate.selected.ok_or(EncodeError::DeviceLost)?);
        let (tx, rx) = mpsc::sync_channel(1);
        let output: Output = Arc::new(move |unit| {
            let ready = Instant::now();
            let valid = !unit.bytes.is_empty()
                && (!unit.keyframe
                    || crate::nvenc::has_refresh_headers(settings.codec, unit.bytes));
            tx.try_send((ready, unit.timestamp_us, valid, unit.keyframe))
                .is_ok()
        });
        let timing = measure(cold, |index| {
            check(probe, start)?;
            pattern.advance(index);
            let refresh = index == 0 || index == WARMUP;
            let info = FrameInfo {
                session_id: 1,
                timestamp_us: index as u64,
                refresh,
                settings,
            };
            let admitted = Instant::now();
            candidate.submit(&frame, info, &output)?;
            let (ready, sequence, valid, keyframe) = rx
                .recv_timeout(TIMEOUT.saturating_sub(admitted.elapsed()))
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => EncodeError::Timeout("probe output"),
                    mpsc::RecvTimeoutError::Disconnected => EncodeError::WorkerStopped,
                })?;
            if sequence != info.timestamp_us || !valid || (refresh && !keyframe) {
                return Err(EncodeError::Unsupported("invalid probe output"));
            }
            Ok(ready.duration_since(admitted))
        })
        .inspect_err(|error| tracing::warn!(?backend, %error, "incomplete encoder series"))?;
        tracing::info!(
            ?backend,
            ?target,
            ?profile,
            worker = candidate.uses_worker(),
            cold_ms = timing.cold.as_secs_f64() * 1000.0,
            p95_ms = timing.p95.as_secs_f64() * 1000.0,
            fps = timing.fps,
            samples = SAMPLES,
            "encoder comparison"
        );
        let trial = Trial {
            backend: *backend,
            target,
            timing,
        };
        report(trial);
        trials.push(trial);
    }
    check(probe, start)?;
    select(profile, &[settings.codec], &trials).ok_or(EncodeError::EncoderNotFound(settings.codec))
}

pub(super) fn measure(
    cold: Duration,
    mut frame: impl FnMut(usize) -> Result<Duration, EncodeError>,
) -> Result<Timing, EncodeError> {
    let mut samples = Vec::with_capacity(SAMPLES);
    for i in 0..WARMUP {
        if frame(i)? >= TIMEOUT {
            return Err(EncodeError::Timeout("encoder warmup"));
        }
    }
    let start = Instant::now();
    for i in WARMUP..WARMUP + SAMPLES {
        let latency = frame(i)?;
        if latency >= TIMEOUT {
            return Err(EncodeError::Timeout("encoder frame"));
        }
        samples.push(latency);
    }
    Timing::complete(cold, samples, start.elapsed())
        .ok_or(EncodeError::Unsupported("incomplete sample"))
}

struct Pattern {
    texture: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    size: (u32, u32),
    strip: Vec<u32>,
}

impl Pattern {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self, EncodeError> {
        let texture = crate::processor::probe_frame(device, size)?;
        // SAFETY: probe_frame verified multithread protection on this context.
        let context = unsafe { device.GetImmediateContext()? };
        let strip = (0..size.0 * 128)
            .map(|p| {
                let (x, y) = (p % size.0, p / size.0);
                if (x / 8 + y / 12) % 2 == 0 {
                    0xffeeeeee
                } else {
                    0xff132544 | (x % 256) << 16
                }
            })
            .collect();
        Ok(Self {
            texture,
            context,
            size,
            strip,
        })
    }

    fn advance(&self, index: usize) {
        let (width, height) = self.size;
        let rows = height.min(64);
        let top = index as u32 * 17 % (height - rows + 1);
        let region = D3D11_BOX {
            left: 0,
            top,
            front: 0,
            right: width,
            bottom: top + rows,
            back: 1,
        };
        let offset = index % 64 * width as usize;
        // SAFETY: The BGRA strip contains 128 rows, offset < 64 and rows <= 64.
        unsafe {
            self.context.UpdateSubresource(
                &self.texture,
                0,
                Some(&region),
                self.strip[offset..].as_ptr().cast(),
                width * 4,
                0,
            );
        }
    }
}
