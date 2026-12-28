use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use windows::Win32::{
    Foundation::LUID,
    Graphics::Dxgi::{IDXGIAdapter, IDXGIFactory4},
};

mod benchmark;
#[cfg(test)]
mod tests;

const WARMUP: usize = 30;
const SAMPLES: usize = 120;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Backend {
    Nvenc,
    Dxgi,
    Hardware,
    Software,
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Adapter {
    luid: i64,
    driver: i64,
}

impl Adapter {
    fn read(adapter: &IDXGIAdapter) -> windows::core::Result<Self> {
        // SAFETY: Both queries use a live DXGI adapter and the IDXGIDevice IID.
        unsafe {
            let id = adapter.GetDesc()?.AdapterLuid;
            Ok(Self {
                luid: (i64::from(id.HighPart) << 32) | i64::from(id.LowPart),
                driver: adapter.CheckInterfaceSupport(&IDXGIDevice::IID)?,
            })
        }
    }

    fn capture(device: &ID3D11Device) -> Option<IDXGIAdapter> {
        // SAFETY: The probe retains a reference to the capture device.
        unsafe { device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok() }
    }

    fn by_luid(adapter: &IDXGIAdapter, luid: i64) -> Option<Self> {
        let id = LUID {
            LowPart: luid as u32,
            HighPart: (luid >> 32) as i32,
        };
        // SAFETY: The adapter owns a reference to its parent DXGI factory.
        unsafe {
            let factory: IDXGIFactory4 = adapter.GetParent().ok()?;
            Self::read(&factory.EnumAdapterByLuid(id).ok()?).ok()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Cpu,
    Gpu(Adapter),
    Unknown,
}

impl Target {
    fn identify(device: &ID3D11Device, (backend, id): (Backend, Option<i64>)) -> Self {
        if backend == Backend::Software {
            return Self::Cpu;
        }
        Adapter::capture(device)
            .and_then(|adapter| match backend {
                Backend::Nvenc => Adapter::read(&adapter).ok(),
                Backend::Hardware | Backend::Dxgi => Adapter::by_luid(&adapter, id?),
                _ => None,
            })
            .map_or(Self::Unknown, Self::Gpu)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Profile {
    capture: Option<Adapter>,
    wgc: bool,
    source: (u32, u32),
    coded: (u32, u32),
    format: InputFormat,
    codec: VideoCodec,
    fps: u32,
    mbps: u32,
}

impl Profile {
    fn new(
        device: &ID3D11Device,
        source: (u32, u32),
        coded: (u32, u32),
        wgc: bool,
        settings: Settings,
    ) -> Self {
        Self {
            capture: Adapter::capture(device).and_then(|a| Adapter::read(&a).ok()),
            wgc,
            source,
            coded,
            format: InputFormat::Nv12,
            codec: settings.codec,
            fps: settings.fps,
            mbps: settings.bitrate_kbps / 1000,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Timing {
    cold: Duration,
    p95: Duration,
    fps: f64,
}

impl Timing {
    fn complete(cold: Duration, mut samples: Vec<Duration>, elapsed: Duration) -> Option<Self> {
        if samples.len() != SAMPLES || elapsed.is_zero() {
            return None;
        }
        samples.sort_unstable();
        Some(Self {
            cold,
            p95: samples[(SAMPLES * 95).div_ceil(100) - 1],
            fps: SAMPLES as f64 / elapsed.as_secs_f64(),
        })
    }

    fn cost(self, fps: u32) -> f64 {
        let rate = f64::from(fps);
        (rate / self.fps).max(self.p95.as_secs_f64() * rate)
    }
}

#[derive(Clone, Copy, Debug)]
struct Trial {
    backend: Backend,
    target: Target,
    timing: Timing,
}

#[derive(Clone, Copy, Debug)]
struct Choice {
    profile: Profile,
    best: Trial,
    fallback: Option<Backend>,
}

fn select(profile: Profile, supported: &[VideoCodec], trials: &[Trial]) -> Option<Choice> {
    if profile.format != InputFormat::Nv12
        || !supported.contains(&profile.codec)
        || !core_protocol::valid_stream_size(profile.coded.0, profile.coded.1)
    {
        return None;
    }
    let pick = |skip: Option<Backend>| {
        let available = trials.iter().filter(|t| Some(t.backend) != skip);
        let cost = available
            .clone()
            .map(|t| t.timing.cost(profile.fps))
            .reduce(f64::min)?;
        available
            .filter(|t| {
                let score = t.timing.cost(profile.fps);
                score <= cost * 1.05 && (cost > 1.0 || score <= 1.0)
            })
            .min_by_key(|t| match t.target {
                Target::Gpu(adapter) if Some(adapter) == profile.capture => 0,
                Target::Cpu => 1,
                _ => 2,
            })
            .copied()
    };
    let best = pick(None)?;
    Some(Choice {
        profile,
        best,
        fallback: pick(Some(best.backend)).map(|t| t.backend),
    })
}

#[derive(Default)]
pub(super) struct Probe {
    cancelled: AtomicBool,
    cached: Mutex<Option<Choice>>,
}

impl Probe {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn invalidate(&self) {
        self.cancel();
        *self.cached.lock().unwrap() = None;
    }

    pub(super) fn reject(&self, backend: Backend, error: &EncodeError) {
        let mut cache = self.cached.lock().unwrap();
        if cache.is_some_and(|c| c.best.backend == backend || c.fallback == Some(backend))
            || matches!(error, EncodeError::DeviceLost)
        {
            *cache = None;
        }
    }

    fn publish(&self, choice: Choice) -> bool {
        let mut cache = self.cached.lock().unwrap();
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        if choice.profile.capture.is_some() && choice.best.target != Target::Unknown {
            *cache = Some(choice);
        }
        true
    }

    fn validated(&self, profile: Profile, actual: Backend, target: Target) -> Option<Choice> {
        let mut cache = self.cached.lock().unwrap();
        let choice = (*cache)?;
        if choice.profile != profile || actual != choice.best.backend {
            return None;
        }
        if target != choice.best.target {
            *cache = None;
            return None;
        }
        Some(choice)
    }

    pub(super) fn verify(
        &self,
        device: &ID3D11Device,
        source: (u32, u32),
        coded: (u32, u32),
        wgc: bool,
        settings: Settings,
        identity: (Backend, Option<i64>),
    ) {
        let Some(choice) = *self.cached.lock().unwrap() else {
            return;
        };
        let profile = Profile::new(device, source, coded, wgc, settings);
        if profile == choice.profile {
            let verified = self
                .validated(profile, identity.0, Target::identify(device, identity))
                .is_some();
            tracing::info!(actual=?identity.0, measured=?choice.best.backend, verified, "encoder comparison after startup IDR");
        }
    }
}
