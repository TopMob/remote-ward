use crate::EncodeError;
use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use windows::core::{s, Interface};
use windows::Win32::Graphics::{Direct3D::Fxc::D3DCompile, Direct3D11::*, Dxgi::Common::*};

const MAX_CACHED_SRVS: usize = 8;

const NATIVE_LUMA_SHADER: &str = r#"
Texture2D<float4> desktop : register(t0);
RWTexture2D<unorm float> plane : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 size;
    plane.GetDimensions(size.x, size.y);
    if (any(id.xy >= size)) return;
    float3 rgb = desktop.Load(int3(id.xy, 0)).rgb;
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    plane[id.xy] = (16.0 + 219.0 * luma) / 255.0;
}
"#;

const NATIVE_CHROMA_SHADER: &str = r#"
Texture2D<float4> desktop : register(t0);
RWTexture2D<unorm float2> plane : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 size;
    plane.GetDimensions(size.x, size.y);
    if (any(id.xy >= size)) return;
    uint2 srcSize;
    desktop.GetDimensions(srcSize.x, srcSize.y);
    uint x = min(id.x * 2, srcSize.x - 1);
    uint y0 = min(id.y * 2, srcSize.y - 1);
    uint y1 = min(y0 + 1, srcSize.y - 1);
    float3 rgb = 0.5 * (
        desktop.Load(int3(x, y0, 0)).rgb +
        desktop.Load(int3(x, y1, 0)).rgb);
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    plane[id.xy] = (128.0 + 112.0 * (rgb.br - luma) / float2(0.9278, 0.7874)) / 255.0;
}
"#;

const BOX_DOWNSCALE_SHADER: &str = r#"
Texture2D<float4> desktop : register(t0);
SamplerState linearClamp : register(s0);
#ifdef CHROMA
RWTexture2D<unorm float2> plane : register(u0);
#else
RWTexture2D<unorm float> plane : register(u0);
#endif

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 size;
    plane.GetDimensions(size.x, size.y);
    if (any(id.xy >= size)) return;
    float2 stepUV = 1.0 / float2(size);
    float2 center = (id.xy + 0.5) * stepUV;
    float3 rgb = 0.0;
    for (int y = 0; y < TAPS_Y; ++y) {
        float oy = ((y + 0.5) / TAPS_Y - 0.5) * stepUV.y;
        for (int x = 0; x < TAPS_X; ++x) {
            float ox = ((x + 0.5) / TAPS_X - 0.5) * stepUV.x;
            rgb += desktop.SampleLevel(linearClamp, center + float2(ox, oy), 0).rgb;
        }
    }
    rgb /= float(TAPS_X * TAPS_Y);
    float luma = dot(rgb, float3(0.2126, 0.7152, 0.0722));
#ifdef CHROMA
    plane[id.xy] = (128.0 + 112.0 * (rgb.br - luma) / float2(0.9278, 0.7874)) / 255.0;
#else
    plane[id.xy] = (16.0 + 219.0 * luma) / 255.0;
#endif
}
"#;

struct CachedSrv {
    view: ID3D11ShaderResourceView,
    // Keeps the COM texture alive while cached so raw pointer keys cannot be aliased.
    _texture_ref: ID3D11Texture2D,
}

struct Slot {
    output: ID3D11Texture2D,
    commands: ID3D11CommandList,
    uavs: [ID3D11UnorderedAccessView; 2],
}

pub(super) struct Compute {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    input: ID3D11Texture2D,
    sampler: ID3D11SamplerState,
    primary: Slot,
    extra: Option<Slot>,
    src: (u32, u32),
    dst: (u32, u32),
    shaders: [ID3D11ComputeShader; 2],
    srv_cache: Mutex<HashMap<usize, CachedSrv>>,
    #[cfg(test)]
    pub(super) direct_srv_hits: AtomicUsize,
    #[cfg(test)]
    pub(super) copy_hits: AtomicUsize,
}

fn compile_box_source(src: (u32, u32), dst: (u32, u32), chroma: bool) -> String {
    let target_w = if chroma { dst.0 / 2 } else { dst.0 };
    let target_h = if chroma { dst.1 / 2 } else { dst.1 };
    let taps_x = ((src.0 as f32 / target_w as f32 / 2.0).ceil() as u32).clamp(2, 8);
    let taps_y = ((src.1 as f32 / target_h as f32 / 2.0).ceil() as u32).clamp(2, 8);
    let chroma_def = if chroma { "#define CHROMA 1\n" } else { "" };
    format!("{chroma_def}#define TAPS_X {taps_x}\n#define TAPS_Y {taps_y}\n{BOX_DOWNSCALE_SHADER}")
}

fn shader(device: &ID3D11Device, source: &str) -> Result<ID3D11ComputeShader, EncodeError> {
    let mut blob = None;
    let mut errors = None;
    let mut shader = None;
    // SAFETY: Source and compiled bytes remain live for both synchronous calls.
    unsafe {
        if let Err(err) = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            Some(&mut errors),
        ) {
            if let Some(error_blob) = errors {
                let ptr = error_blob.GetBufferPointer().cast::<u8>();
                let len = error_blob.GetBufferSize().min(4096);
                if !ptr.is_null() && len > 0 {
                    let bytes = std::slice::from_raw_parts(ptr, len);
                    let message = String::from_utf8_lossy(bytes);
                    tracing::warn!(error = %message.trim_end_matches('\0').trim(), "HLSL shader compile failed");
                }
            }
            return Err(err.into());
        }
        let blob = blob.ok_or(EncodeError::DeviceLost)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize());
        device.CreateComputeShader(bytes, None, Some(&mut shader))?;
    }
    shader.ok_or(EncodeError::DeviceLost)
}

fn create_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState, EncodeError> {
    let mut sampler = None;
    // SAFETY: `device` is live and the sampler description is initialized on the stack.
    unsafe {
        device.CreateSamplerState(
            &D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxAnisotropy: 1,
                ..Default::default()
            },
            Some(&mut sampler),
        )?;
    }
    sampler.ok_or(EncodeError::DeviceLost)
}

fn record(
    device: &ID3D11Device,
    input: &ID3D11Texture2D,
    sampler: &ID3D11SamplerState,
    dst: (u32, u32),
    shaders: &[ID3D11ComputeShader; 2],
) -> Result<Slot, EncodeError> {
    let output = super::texture(device, dst, DXGI_FORMAT_NV12, D3D11_BIND_UNORDERED_ACCESS)?;
    let mut list = None;
    let uavs;
    // SAFETY: The recorded list retains its bindings. Separate dispatches avoid
    // simultaneous writable views of different planes of the same resource.
    unsafe {
        let mut deferred = None;
        device.CreateDeferredContext(0, Some(&mut deferred))?;
        let deferred = deferred.ok_or(EncodeError::DeviceLost)?;
        let mut srv = None;
        device.CreateShaderResourceView(input, None, Some(&mut srv))?;
        deferred.CSSetShaderResources(0, Some(&[Some(srv.ok_or(EncodeError::DeviceLost)?)]));
        deferred.CSSetSamplers(0, Some(&[Some(sampler.clone())]));
        let mut plane_uavs = Vec::with_capacity(2);
        for (i, format) in [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM]
            .into_iter()
            .enumerate()
        {
            let mut view = None;
            device.CreateUnorderedAccessView(
                &output,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                }),
                Some(&mut view),
            )?;
            let view = view.ok_or(EncodeError::DeviceLost)?;
            let bound = Some(view.clone());
            deferred.CSSetUnorderedAccessViews(0, 1, Some(&bound), None);
            deferred.CSSetShader(&shaders[i], None);
            deferred.Dispatch((dst.0 >> i).div_ceil(8), (dst.1 >> i).div_ceil(8), 1);
            plane_uavs.push(view);
        }
        deferred.FinishCommandList(false, Some(&mut list))?;
        uavs = plane_uavs.try_into().map_err(|_| EncodeError::DeviceLost)?;
    }
    Ok(Slot {
        output,
        commands: list.ok_or(EncodeError::DeviceLost)?,
        uavs,
    })
}

impl Compute {
    pub(super) fn new(
        device: &ID3D11Device,
        src: (u32, u32),
        dst: (u32, u32),
    ) -> Result<Self, EncodeError> {
        super::validate_src_size(src)?;
        super::validate_nv12_size(dst)?;
        // Fallback staging surface for capture textures that do not support SRV binding.
        let input = super::texture(
            device,
            src,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_SHADER_RESOURCE,
        )?;
        let sampler = create_sampler(device)?;
        let shaders = if src == dst {
            [
                shader(device, NATIVE_LUMA_SHADER)?,
                shader(device, NATIVE_CHROMA_SHADER)?,
            ]
        } else if src.0 > dst.0 * 2 || src.1 > dst.1 * 2 {
            let luma_src = compile_box_source(src, dst, false);
            let chroma_src = compile_box_source(src, dst, true);
            [shader(device, &luma_src)?, shader(device, &chroma_src)?]
        } else {
            [
                shader(device, include_str!("scale.hlsl"))?,
                shader(
                    device,
                    concat!("#define CHROMA 1\n", include_str!("scale.hlsl")),
                )?,
            ]
        };
        let primary = record(device, &input, &sampler, dst, &shaders)?;
        // SAFETY: Caller enables multithread protection before creating the converter.
        let context = unsafe { device.GetImmediateContext()? };
        Ok(Self {
            device: device.clone(),
            context,
            input,
            sampler,
            primary,
            extra: None,
            src,
            dst,
            shaders,
            srv_cache: Mutex::new(HashMap::new()),
            #[cfg(test)]
            direct_srv_hits: AtomicUsize::new(0),
            #[cfg(test)]
            copy_hits: AtomicUsize::new(0),
        })
    }

    pub(super) fn output(&self) -> &ID3D11Texture2D {
        &self.primary.output
    }

    pub(super) fn worker_slots(
        &mut self,
        device: &ID3D11Device,
    ) -> Result<[ID3D11Texture2D; 2], EncodeError> {
        let slot = record(device, &self.input, &self.sampler, self.dst, &self.shaders)?;
        let slots = [self.primary.output.clone(), slot.output.clone()];
        self.extra = Some(slot);
        Ok(slots)
    }

    fn input_srv(
        &self,
        input: &ID3D11Texture2D,
        cache_input: bool,
    ) -> Result<ID3D11ShaderResourceView, EncodeError> {
        let key = input.as_raw() as usize;
        if cache_input {
            let mut cache = self
                .srv_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = cache.get(&key) {
                return Ok(entry.view.clone());
            }
            if cache.len() >= MAX_CACHED_SRVS {
                cache.clear();
            }
            let mut srv = None;
            // SAFETY: `self.device` created or shares `input` with SRV bind flag verified.
            unsafe {
                self.device
                    .CreateShaderResourceView(input, None, Some(&mut srv))?;
            }
            let view = srv.ok_or(EncodeError::DeviceLost)?;
            cache.insert(
                key,
                CachedSrv {
                    view: view.clone(),
                    _texture_ref: input.clone(),
                },
            );
            return Ok(view);
        }
        let mut srv = None;
        // SAFETY: `self.device` created or shares `input` with SRV bind flag verified.
        unsafe {
            self.device
                .CreateShaderResourceView(input, None, Some(&mut srv))?;
        }
        srv.ok_or(EncodeError::DeviceLost)
    }

    pub(super) fn convert_into_impl(
        &self,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
        cache_input: bool,
    ) -> Result<(), EncodeError> {
        let slot = std::iter::once(&self.primary)
            .chain(&self.extra)
            .find(|slot| &slot.output == output)
            .ok_or(EncodeError::DeviceLost)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `input` is a live COM `ID3D11Texture2D` reference.
        unsafe {
            input.GetDesc(&mut desc);
        }
        let can_bind_srv = (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0
            && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            && (desc.Width, desc.Height) == self.src
            && desc.MipLevels == 1
            && desc.ArraySize == 1
            && desc.SampleDesc.Count == 1;
        if can_bind_srv {
            let srv = self.input_srv(input, cache_input)?;
            // SAFETY: Immediate context is multithread-protected. Separate dispatches keep
            // Y and UV UAV bindings disjoint, and all temporary bindings are cleared on exit
            // so neither `input` nor `output` stays bound to the context.
            unsafe {
                self.context.CSSetShaderResources(0, Some(&[Some(srv)]));
                self.context
                    .CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                for (i, uav) in slot.uavs.iter().enumerate() {
                    let bound = Some(uav.clone());
                    self.context
                        .CSSetUnorderedAccessViews(0, 1, Some(&bound), None);
                    self.context.CSSetShader(&self.shaders[i], None);
                    self.context.Dispatch(
                        (self.dst.0 >> i).div_ceil(8),
                        (self.dst.1 >> i).div_ceil(8),
                        1,
                    );
                }
                let empty_uav: [Option<ID3D11UnorderedAccessView>; 1] = [None];
                self.context
                    .CSSetUnorderedAccessViews(0, 1, Some(empty_uav.as_ptr()), None);
                self.context.CSSetShaderResources(0, Some(&[None]));
                self.context.CSSetSamplers(0, Some(&[None]));
                self.context.CSSetShader(None, None);
            }
            #[cfg(test)]
            self.direct_srv_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        // SAFETY: Capture and conversion use the same device and ordered context.
        // Restore the caller's bindings after replay.
        unsafe {
            self.context.CopyResource(&self.input, input);
            self.context.ExecuteCommandList(&slot.commands, true);
        }
        #[cfg(test)]
        self.copy_hits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn flush(&self) {
        // SAFETY: `self.context` is the protected D3D11 immediate context for this device.
        unsafe {
            self.context.Flush();
        }
    }

    #[cfg(test)]
    pub(super) fn srv_cache_len(&self) -> usize {
        self.srv_cache.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(super) fn srv_cache_is_empty(&self) -> bool {
        self.srv_cache.lock().unwrap().is_empty()
    }
}
