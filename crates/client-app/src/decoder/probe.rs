use super::*;
use std::sync::Mutex;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};

// Output location does not establish whether the transform used hardware decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    RenderTexture,
    CpuUpload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub codec: VideoCodec,
    pub delivery: Delivery,
    // Median warm call time on the small fixture, excluding validation readback.
    pub sample_us: u64,
}

/// Rank proven paths once at connection time. The fixture can expose a slow
/// decoder, but cannot certify throughput at the negotiated dimensions.
pub(crate) fn rank_routes(routes: &mut [Route], preferred: Option<VideoCodec>, fps: u32) {
    let budget = 1_000_000 / u64::from(fps.max(1));
    routes.sort_unstable_by_key(|r| {
        let over_budget = r.sample_us > budget;
        (
            preferred.is_some_and(|codec| codec != r.codec),
            over_budget,
            if over_budget { r.sample_us } else { 0 },
            r.delivery == Delivery::CpuUpload,
            r.codec != VideoCodec::H264,
        )
    });
}

fn select(
    codec: VideoCodec,
    shared: bool,
    mut trial: impl FnMut(bool) -> Option<(Delivery, u64)>,
) -> Option<Route> {
    if shared {
        if let Some((Delivery::RenderTexture, sample_us)) = trial(true) {
            return Some(Route {
                codec,
                delivery: Delivery::RenderTexture,
                sample_us,
            });
        }
    }
    let (Delivery::CpuUpload, sample_us) = trial(false)? else {
        return None;
    };
    Some(Route {
        codec,
        delivery: Delivery::CpuUpload,
        sample_us,
    })
}

// One instance per renderer generation. Only background threads may wait on the
// probe lock. Never retain a decoder session or a sample in this cache.
#[derive(Default)]
pub(crate) struct DecoderProbe {
    device: Option<ID3D11Device>,
    cache: Mutex<Option<(Instant, Vec<Route>)>>,
}

impl DecoderProbe {
    pub fn new(device: ID3D11Device) -> Self {
        Self {
            device: Some(device),
            cache: Mutex::default(),
        }
    }

    pub fn invalidate(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn device_lost(&self) -> bool {
        self.device
            .as_ref()
            // SAFETY: GetDeviceRemovedReason queries the live COM device without mutating state.
            .is_some_and(|dev| unsafe { dev.GetDeviceRemovedReason().is_err() })
    }

    pub fn snapshot(&self) -> Option<Vec<Route>> {
        if self.device_lost() {
            if let Ok(mut cache) = self.cache.try_lock() {
                *cache = None;
            }
            return None;
        }
        let cache = self.cache.try_lock().ok()?;
        cache.as_ref().map(|(_, routes)| routes.clone())
    }

    pub fn routes(&self) -> Vec<Route> {
        if self.device_lost() {
            self.invalidate();
            return Vec::new();
        }
        self.cached(|| {
            // Probe GPU zero-copy on a private device on the same adapter so trial
            // readbacks never stall the renderer's live immediate context.
            let probe_device = self.device.as_ref().and_then(|renderer_device| {
                if !is_multithread_protected(renderer_device) {
                    tracing::warn!(
                        "Контекст рендерера не защищен ID3D11Multithread; проба zero-copy пропущена"
                    );
                    return None;
                }
                match create_video_d3d11_device_on_adapter(renderer_device) {
                    Ok(dev) => Some(dev),
                    Err(error) => {
                        tracing::debug!(%error, "не удалось создать изолированное устройство для пробы декодера");
                        None
                    }
                }
            });
            [VideoCodec::H264, VideoCodec::HEVC]
                .into_iter()
                .filter_map(|codec| {
                    select(codec, probe_device.is_some(), |shared| {
                        let device = if shared { probe_device.clone() } else { None };
                        match MftVideoDecoder::trial_decode(codec, device) {
                            Ok(result) => result,
                            Err(error) => {
                                tracing::debug!(?codec,shared,%error,"decoder trial failed");
                                None
                            }
                        }
                    })
                })
                .collect()
        })
    }

    fn cached(&self, run: impl FnOnce() -> Vec<Route>) -> Vec<Route> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, routes)) = cache.as_ref() {
            let ttl = if routes.len() == 2 { 300 } else { 10 };
            if at.elapsed() < Duration::from_secs(ttl) {
                return routes.clone();
            }
        }
        let routes = run();
        *cache = Some((Instant::now(), routes.clone()));
        routes
    }

    pub fn device_for(&self, route: Route) -> Option<ID3D11Device> {
        if self.device_lost() {
            return None;
        }
        self.device.clone().filter(|dev| {
            route.delivery == Delivery::RenderTexture && is_multithread_protected(dev)
        })
    }
}

pub(super) fn uniform_luma_level(
    data: &[u8],
    pitch: usize,
    width: usize,
    height: usize,
) -> Option<u8> {
    if width == 0 || height == 0 || pitch < width {
        return None;
    }
    let min_len = (height - 1).checked_mul(pitch)?.checked_add(width)?;
    if data.len() < min_len {
        return None;
    }
    let samples = [
        (0, 0),
        (width - 1, 0),
        (0, height - 1),
        (width - 1, height - 1),
        (width / 2, height / 2),
    ];
    let mut first = None;
    let mut bright = None;
    for (x, y) in samples {
        let luma = data[y * pitch + x];
        if (40..=210).contains(&luma) {
            return None;
        }
        let is_bright = luma > 210;
        if bright
            .replace(is_bright)
            .is_some_and(|prev| prev != is_bright)
        {
            return None;
        }
        first.get_or_insert(luma);
    }
    first
}

pub(super) fn texture_level(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    subresource: u32,
    crop: (u32, u32),
) -> Result<u8, DecodeError> {
    // Exercise the same NV12 allocation, plane views, crop and copy as playback.
    // A small synchronous readback is confined to the startup fixture on the probe device.
    let (target, _y, _uv) = crate::renderer::nv12_target(device, 320, 240)?;
    // SAFETY: All resources are owned during submission. Map blocks until the
    // copy completes and sampled luma bytes are validated before Unmap.
    unsafe {
        let context = device.GetImmediateContext()?;
        crate::renderer::copy_nv12(
            device,
            &context,
            &target,
            texture,
            subresource,
            crop,
            (320, 240),
        )?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        target.GetDesc(&mut desc);
        desc.BindFlags = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.ok_or(windows::core::Error::from(
            windows::Win32::Foundation::E_POINTER,
        ))?;
        context.CopyResource(&staging, &target);
        let mapped = crate::renderer::Mapping::new(&context, &staging, D3D11_MAP_READ)?;
        let pitch = mapped.pitch();
        if pitch < 320 {
            return Err(DecodeError::ProcessOutputFailed(format!(
                "Некорректный шаг строк staging-текстуры: {pitch}"
            )));
        }
        let len = (240usize - 1)
            .checked_mul(pitch)
            .and_then(|rows| rows.checked_add(320))
            .ok_or_else(|| {
                DecodeError::ProcessOutputFailed(format!(
                    "Переполнение размера staging-текстуры при шаге строк: {pitch}"
                ))
            })?;
        let slice = std::slice::from_raw_parts(mapped.data.as_ptr(), len);
        uniform_luma_level(slice, pitch, 320, 240).ok_or_else(|| {
            DecodeError::ProcessOutputFailed("Неоднородная яркость тестового кадра".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Delivery::*;

    #[test]
    fn texture_preferred_and_cpu_requires_independent_proof() {
        let codec = VideoCodec::H264;
        assert_eq!(
            select(codec, true, |shared| {
                assert!(shared);
                Some((RenderTexture, 100))
            })
            .unwrap()
            .delivery,
            RenderTexture
        );
        assert!(select(codec, true, |shared| shared.then_some((CpuUpload, 200))).is_none());
        assert_eq!(
            select(codec, true, |shared| (!shared).then_some((CpuUpload, 200)))
                .unwrap()
                .delivery,
            CpuUpload
        );
        assert!(select(codec, false, |shared| {
            assert!(!shared);
            None
        })
        .is_none());
    }

    #[test]
    fn ranking_is_stable_and_preserves_manual_preference_and_fallback() {
        let avc = Route {
            codec: VideoCodec::H264,
            delivery: CpuUpload,
            sample_us: 500,
        };
        let hevc = Route {
            codec: VideoCodec::HEVC,
            delivery: RenderTexture,
            sample_us: 1500,
        };
        for mut routes in [[avc, hevc], [hevc, avc]] {
            rank_routes(&mut routes, None, 60);
            assert_eq!(routes, [hevc, avc]);
            rank_routes(&mut routes, Some(VideoCodec::H264), 60);
            assert_eq!(routes, [avc, hevc]);
            rank_routes(&mut routes, Some(VideoCodec::HEVC), 60);
            assert_eq!(routes, [hevc, avc]);
        }
        let mut single = [avc];
        rank_routes(&mut single, Some(VideoCodec::HEVC), 60);
        assert_eq!(single, [avc]);
        rank_routes(&mut [], None, 0);
    }

    #[test]
    fn auto_respects_frame_budget_and_breaks_ties_with_avc() {
        let avc = Route {
            codec: VideoCodec::H264,
            delivery: CpuUpload,
            sample_us: 2000,
        };
        let hevc = Route {
            codec: VideoCodec::HEVC,
            delivery: RenderTexture,
            sample_us: 10000,
        };
        let mut routes = [avc, hevc];
        rank_routes(&mut routes, None, 60);
        assert_eq!(routes[0], hevc);
        rank_routes(&mut routes, None, 120);
        assert_eq!(routes[0], avc);
        routes[0].sample_us = 12000;
        rank_routes(&mut routes, None, 120);
        assert_eq!(routes[0], hevc);
        routes[0].delivery = CpuUpload;
        rank_routes(&mut routes, None, 60);
        assert_eq!(routes[0].codec, VideoCodec::H264);
    }

    #[test]
    fn generation_and_expiry_bound_cached_results() {
        let probe = DecoderProbe::default();
        let other = DecoderProbe::default();
        assert_eq!(
            probe.cached(|| {
                assert_eq!(probe.snapshot(), None);
                vec![]
            }),
            vec![]
        );
        assert_eq!(probe.cached(|| panic!()), vec![]);
        assert_eq!(other.snapshot(), None);
        probe.cache.lock().unwrap().as_mut().unwrap().0 -= Duration::from_secs(11);
        let route = Route {
            codec: VideoCodec::H264,
            delivery: CpuUpload,
            sample_us: 200,
        };
        assert_eq!(probe.cached(|| vec![route]), vec![route]);
        probe.invalidate();
        assert_eq!(probe.snapshot(), None);
    }

    #[test]
    fn uniform_luma_checks_corners_and_center() {
        let mut black = vec![16u8; 8 * 4];
        assert_eq!(uniform_luma_level(&black, 8, 6, 4), Some(16));
        black[2 * 8 + 3] = 235;
        assert_eq!(uniform_luma_level(&black, 8, 6, 4), None);
        let mut mid = vec![128u8; 8 * 4];
        assert_eq!(uniform_luma_level(&mid, 8, 6, 4), None);
        mid.fill(235);
        assert_eq!(uniform_luma_level(&mid, 8, 6, 4), Some(235));
        assert_eq!(uniform_luma_level(&mid[..10], 8, 6, 4), None);
        assert_eq!(uniform_luma_level(&mid, 4, 6, 4), None);
    }
}
