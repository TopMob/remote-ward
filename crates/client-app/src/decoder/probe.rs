use super::*;
use std::sync::Mutex;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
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
}

fn select(
    codec: VideoCodec,
    shared: bool,
    mut trial: impl FnMut(bool) -> Option<Delivery>,
) -> Option<Route> {
    let delivery = if shared && trial(true) == Some(Delivery::RenderTexture) {
        Delivery::RenderTexture
    } else if trial(false) == Some(Delivery::CpuUpload) {
        Delivery::CpuUpload
    } else {
        return None;
    };
    Some(Route { codec, delivery })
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

    pub fn snapshot(&self) -> Option<Vec<Route>> {
        let cache = self.cache.try_lock().ok()?;
        cache.as_ref().map(|(_, routes)| routes.clone())
    }

    pub fn routes(&self) -> Vec<Route> {
        self.cached(|| {
            [VideoCodec::H264, VideoCodec::HEVC]
                .into_iter()
                .filter_map(|codec| {
                    select(codec, self.device.is_some(), |shared| {
                        let device = if shared { self.device.clone() } else { None };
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
        self.device
            .clone()
            .filter(|_| route.delivery == Delivery::RenderTexture)
    }
}

pub(super) fn texture_level(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    subresource: u32,
    crop: (u32, u32),
) -> Result<u8, DecodeError> {
    // Exercise the same NV12 allocation, plane views, crop and copy as playback.
    // A small synchronous readback is confined to the startup fixture.
    let (target, _y, _uv) = crate::renderer::nv12_target(device, 320, 240)?;
    // SAFETY: All resources are owned during submission. Map blocks until the
    // copy completes and the first visible luma byte is read before Unmap.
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
            windows::Win32::Foundation::E_FAIL,
        ))?;
        context.CopyResource(&staging, &target);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let level = *mapped.pData.cast::<u8>();
        context.Unmap(&staging, 0);
        Ok(level)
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
                Some(RenderTexture)
            })
            .unwrap()
            .delivery,
            RenderTexture
        );
        assert!(select(codec, true, |shared| shared.then_some(CpuUpload)).is_none());
        assert_eq!(
            select(codec, true, |shared| (!shared).then_some(CpuUpload))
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
        };
        assert_eq!(probe.cached(|| vec![route]), vec![route]);
        probe.invalidate();
        assert_eq!(probe.snapshot(), None);
    }
}
