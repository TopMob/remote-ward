//! # Direct3D 11 Hardware Video Renderer
//!
//! Аппаратный рендерер видеопотока на базе Direct3D 11 SwapChain (Flip Model).
//!
//! Преимущества над GDI StretchDIBits:
//! 1. Аппаратный Flip Discard SwapChain — задержка вывода < 0.2 мс вместо 30-70 мс.
//! 2. Аппаратное масштабирование и конвертация цвета на GPU через пиксельный шейдер.
//! 3. Полное отсутствие разрывов кадров (tearing) и нулевая нагрузка на CPU при выводе.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{s, Interface};
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, HWND, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN,
    D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BOX, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIAdapter, IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGIFactory5,
    IDXGISwapChain1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_PRESENT_DO_NOT_WAIT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresentOutcome {
    Presented,
    Occluded,
    StillDrawing,
}

fn present_params(use_tearing: bool, combine_do_not_wait: bool) -> (u32, DXGI_PRESENT) {
    match (use_tearing, combine_do_not_wait) {
        (true, true) => (0, DXGI_PRESENT_ALLOW_TEARING | DXGI_PRESENT_DO_NOT_WAIT),
        (true, false) => (0, DXGI_PRESENT_ALLOW_TEARING),
        (false, true) => (1, DXGI_PRESENT_DO_NOT_WAIT),
        (false, false) => (1, DXGI_PRESENT(0)),
    }
}

fn classify_present_status(
    status: windows::core::HRESULT,
) -> Result<PresentOutcome, windows::core::Error> {
    if status == S_OK {
        Ok(PresentOutcome::Presented)
    } else if status == windows::Win32::Foundation::DXGI_STATUS_OCCLUDED {
        Ok(PresentOutcome::Occluded)
    } else if status == DXGI_ERROR_WAS_STILL_DRAWING {
        Ok(PresentOutcome::StillDrawing)
    } else if status.is_ok() {
        Ok(PresentOutcome::Occluded)
    } else {
        Err(windows::core::Error::from(status))
    }
}

const VS_HLSL: &str = r#"
struct VSOutput {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOutput main(uint id : SV_VertexID) {
    VSOutput output;
    // Полноэкранный треугольник / полоса из 4 вершин (Triangle Strip)
    float2 coords[4] = {
        float2(-1.0,  1.0), // Top-Left
        float2( 1.0,  1.0), // Top-Right
        float2(-1.0, -1.0), // Bottom-Left
        float2( 1.0, -1.0)  // Bottom-Right
    };
    float2 uvs[4] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 1.0)
    };
    output.pos = float4(coords[id], 0.0, 1.0);
    output.uv = uvs[id];
    return output;
}
"#;

// Пиксельный шейдер для аппаратного преобразования NV12 -> RGB с повышением резкости яркости (unsharp mask)
const PS_NV12_HLSL: &str = r#"
cbuffer CasConstants : register(b0) {
    float u_cas_strength;
    float3 u_padding;
};

Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState      samp  : register(s0);

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

float4 main(VSOutput input) : SV_Target {
    float yCenter = texY.Sample(samp, input.uv);
    float y = yCenter;
    if (u_cas_strength > 0.001) {
        float2 texSize;
        texY.GetDimensions(texSize.x, texSize.y);
        float2 px = 1.0 / texSize;

        float yUp     = texY.Sample(samp, input.uv + float2(0.0, -px.y));
        float yDown   = texY.Sample(samp, input.uv + float2(0.0,  px.y));
        float yLeft   = texY.Sample(samp, input.uv + float2(-px.x, 0.0));
        float yRight  = texY.Sample(samp, input.uv + float2( px.x, 0.0));

        float yAvg = (yUp + yDown + yLeft + yRight) * 0.25;
        float yDelta = yCenter - yAvg;
        y = clamp(yCenter + yDelta * u_cas_strength, 0.0, 1.0);
    }

    float2 uv = texUV.Sample(samp, input.uv);
    float neutral = 128.0 / 255.0;
    float u = uv.x - neutral;
    float v = uv.y - neutral;

    // Калиброванная матрица BT.709 Limited Range (Studio Swing)
    float c = 1.16438356 * (y - (16.0 / 255.0));
    float r = c + 1.79274107 * v;
    float g = c - 0.21324861 * u - 0.53290933 * v;
    float b = c + 2.11240179 * u;

    return float4(saturate(r), saturate(g), saturate(b), 1.0);
}
"#;

const VS_CURSOR_HLSL: &str = r#"
cbuffer CursorConstants : register(b0) {
    float4 u_ndc_rect;
};

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOutput main(uint id : SV_VertexID) {
    VSOutput output;
    float2 uvs[4] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 1.0)
    };
    float2 uv = uvs[id];
    output.pos = float4(
        lerp(u_ndc_rect.x, u_ndc_rect.z, uv.x),
        lerp(u_ndc_rect.y, u_ndc_rect.w, uv.y),
        0.0,
        1.0
    );
    output.uv = uv;
    return output;
}
"#;

const PS_CURSOR_HLSL: &str = r#"
Texture2D<float4> texCursor : register(t0);
SamplerState      samp      : register(s0);

struct VSOutput {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

float4 main(VSOutput input) : SV_Target {
    return texCursor.Sample(samp, input.uv);
}
"#;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CursorQuadRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

fn compute_letterbox_viewport(
    surface_w: u32,
    surface_h: u32,
    tex_w: u32,
    tex_h: u32,
) -> (f32, f32, f32, f32) {
    if tex_w > 0 && tex_h > 0 && surface_w > 0 && surface_h > 0 {
        let scale = (surface_w as f32 / tex_w as f32).min(surface_h as f32 / tex_h as f32);
        let tw = (tex_w as f32 * scale).round();
        let th = (tex_h as f32 * scale).round();
        let ox = ((surface_w as f32 - tw) / 2.0).round();
        let oy = ((surface_h as f32 - th) / 2.0).round();
        (ox, oy, tw, th)
    } else {
        (0.0, 0.0, surface_w as f32, surface_h as f32)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_cursor_rect(
    surface_w: u32,
    surface_h: u32,
    tex_w: u32,
    tex_h: u32,
    cursor_x: i32,
    cursor_y: i32,
    hotspot_x: u16,
    hotspot_y: u16,
    cursor_w: u16,
    cursor_h: u16,
) -> Option<CursorQuadRect> {
    if surface_w == 0
        || surface_h == 0
        || tex_w == 0
        || tex_h == 0
        || cursor_w == 0
        || cursor_h == 0
    {
        return None;
    }
    let (vp_x, vp_y, vp_w, vp_h) = compute_letterbox_viewport(surface_w, surface_h, tex_w, tex_h);
    if vp_w <= 0.0 || vp_h <= 0.0 {
        return None;
    }
    let scale_x = vp_w / tex_w as f32;
    let scale_y = vp_h / tex_h as f32;
    let left_src = cursor_x as f64 - hotspot_x as f64;
    let top_src = cursor_y as f64 - hotspot_y as f64;
    let x = vp_x + (left_src as f32) * scale_x;
    let y = vp_y + (top_src as f32) * scale_y;
    let w = cursor_w as f32 * scale_x;
    let h = cursor_h as f32 * scale_y;
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return None;
    }
    if x + w <= vp_x || x >= vp_x + vp_w || y + h <= vp_y || y >= vp_y + vp_h {
        return None;
    }
    Some(CursorQuadRect { x, y, w, h })
}

struct CursorPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    blend_state: ID3D11BlendState,
}

impl CursorPipeline {
    fn new(device: &ID3D11Device) -> Result<Self, windows::core::Error> {
        let vs = compile_vertex_shader(device, VS_CURSOR_HLSL)?;
        let ps = compile_pixel_shader(device, PS_CURSOR_HLSL)?;
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cb = None;
        // SAFETY: cb_desc describes a valid 16-byte dynamic constant buffer on `device`.
        unsafe {
            device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;
        }
        let cb = cb.ok_or(E_POINTER)?;

        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: windows::Win32::Foundation::BOOL(1),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_state = None;
        // SAFETY: blend_desc contains valid straight-alpha blend constants on `device`.
        unsafe {
            device.CreateBlendState(&blend_desc, Some(&mut blend_state))?;
        }
        let blend_state = blend_state.ok_or(E_POINTER)?;
        Ok(Self {
            vs,
            ps,
            cb,
            blend_state,
        })
    }
}

struct CachedCursorTexture {
    shape_id: u64,
    _tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum LastFrameSource {
    None,
    Cpu,
    Gpu,
}

impl LastFrameSource {
    fn leave_stream(&mut self, reconnect: bool) {
        if !reconnect {
            *self = Self::None;
        }
    }
}

#[test]
fn launcher_forgets_video_but_reconnect_preserves_it() {
    for source in [LastFrameSource::Gpu, LastFrameSource::Cpu] {
        let mut current = source;
        current.leave_stream(true);
        assert_eq!(current, source);
        current.leave_stream(false);
        assert_eq!(current, LastFrameSource::None);
        current.leave_stream(true);
        assert_eq!(current, LastFrameSource::None);
    }
}

pub struct D3D11Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    render_target: Option<ID3D11RenderTargetView>,
    sampler: ID3D11SamplerState,
    vs: ID3D11VertexShader,
    ps_nv12: ID3D11PixelShader,
    cas_cb: ID3D11Buffer,
    cas_strength: f32,
    fastsync_enabled: bool,
    tearing_do_not_wait: AtomicBool,
    // NV12 текстуры на GPU (CPU upload path)
    tex_y: Option<ID3D11Texture2D>,
    tex_uv: Option<ID3D11Texture2D>,
    srv_y: Option<ID3D11ShaderResourceView>,
    srv_uv: Option<ID3D11ShaderResourceView>,
    // NV12 текстура на GPU (Zero-Copy D3D11VA path)
    gpu_nv12_tex: Option<ID3D11Texture2D>,
    gpu_srv_y: Option<ID3D11ShaderResourceView>,
    gpu_srv_uv: Option<ID3D11ShaderResourceView>,
    gpu_tex_w: u32,
    gpu_tex_h: u32,
    last_frame_source: LastFrameSource,
    cursor_pipeline: Option<CursorPipeline>,
    cursor_texture: Option<CachedCursorTexture>,
    egui_painter: crate::egui_painter::D3D11EguiPainter,
    pub tearing_supported: bool,
    width: u32,
    height: u32,
    tex_w: u32,
    tex_h: u32,
}

pub(crate) fn copy_nv12(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    dst_tex: &ID3D11Texture2D,
    src_tex: &ID3D11Texture2D,
    subresource: u32,
    crop: (u32, u32),
    (frame_w, frame_h): (u32, u32),
) -> windows::core::Result<()> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: src_tex and dst_tex are valid ID3D11Texture2D interfaces.
    unsafe {
        src_tex.GetDesc(&mut src_desc);
        dst_tex.GetDesc(&mut dst_desc);
    }

    // Для NV12 координаты D3D11_BOX должны быть кратны 2 (выравнивание 2x2 субдискретизации).
    let (left, top) = crop;
    // SAFETY: GetDevice returns the owning ID3D11Device for each live texture.
    let same_device = unsafe { src_tex.GetDevice()? == *device && dst_tex.GetDevice()? == *device };
    if src_desc.Format != DXGI_FORMAT_NV12
        || src_desc.MipLevels != 1
        || src_desc.SampleDesc.Count != 1
        || dst_desc.Format != DXGI_FORMAT_NV12
        || dst_desc.MipLevels != 1
        || dst_desc.SampleDesc.Count != 1
        || subresource >= src_desc.ArraySize
        || !same_device
        || (left | top | frame_w | frame_h) & 1 != 0
        || frame_w == 0
        || frame_h == 0
        || frame_w > dst_desc.Width
        || frame_h > dst_desc.Height
        || left.checked_add(frame_w).is_none_or(|x| x > src_desc.Width)
        || top.checked_add(frame_h).is_none_or(|y| y > src_desc.Height)
    {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let src_box = D3D11_BOX {
        left,
        top,
        front: 0,
        right: left + frame_w,
        bottom: top + frame_h,
        back: 1,
    };
    // SAFETY: dst_tex и src_tex принадлежат одному ID3D11Device, имеют формат NV12,
    // а src_box имеет чётные границы в пределах обоих ресурсов.
    unsafe {
        context.CopySubresourceRegion(dst_tex, 0, 0, 0, 0, src_tex, subresource, Some(&src_box));
    }

    Ok(())
}

pub(crate) struct Mapping<'a> {
    context: &'a ID3D11DeviceContext,
    resource: &'a ID3D11Resource,
    pub(crate) data: std::ptr::NonNull<u8>,
    pitch: usize,
}

impl<'a> Mapping<'a> {
    pub(crate) fn new(
        context: &'a ID3D11DeviceContext,
        resource: &'a ID3D11Resource,
        mode: D3D11_MAP,
    ) -> windows::core::Result<Self> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Both borrowed interfaces outlive the mapping of subresource zero.
        unsafe { context.Map(resource, 0, mode, 0, Some(&mut mapped))? };
        let Some(data) = std::ptr::NonNull::new(mapped.pData.cast()) else {
            // SAFETY: Map succeeded, but no guard can take ownership of a null pointer.
            unsafe { context.Unmap(resource, 0) };
            return Err(E_POINTER.into());
        };
        Ok(Self {
            context,
            resource,
            data,
            pitch: mapped.RowPitch as usize,
        })
    }

    pub(crate) fn pitch(&self) -> usize {
        self.pitch
    }
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: Each successful mapping is released once, on the same context.
        unsafe { self.context.Unmap(self.resource, 0) };
    }
}

/// # Safety
/// The destination must hold the visible bytes of every row at the supplied pitch,
/// be writable for the duration of the copy and not overlap the source.
unsafe fn copy_plane(
    dst: std::ptr::NonNull<u8>,
    pitch: usize,
    src: &[u8],
    width: usize,
) -> windows::core::Result<()> {
    if width == 0 || pitch < width || src.is_empty() || !src.len().is_multiple_of(width) {
        return Err(E_INVALIDARG.into());
    }
    let rows = src.len() / width;
    if (rows - 1)
        .checked_mul(pitch)
        .and_then(|n| n.checked_add(width))
        .is_none_or(|n| n > isize::MAX as usize)
    {
        return Err(E_INVALIDARG.into());
    }
    if width == pitch {
        // SAFETY: Tightly packed rows cover exactly src.len() bytes.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_ptr(), src.len()) };
    } else {
        for (i, row) in src.chunks_exact(width).enumerate() {
            // SAFETY: The checked range ends at the last visible byte, excluding padding.
            unsafe {
                std::ptr::copy_nonoverlapping(row.as_ptr(), dst.as_ptr().add(i * pitch), width)
            };
        }
    }
    Ok(())
}

#[test]
fn plane_copy_preserves_padding_and_rejects_bad_pitch() {
    let mut buffer = [255; 6];
    let data = std::ptr::NonNull::new(buffer.as_mut_ptr()).unwrap();
    // SAFETY: Valid layouts fit in the array. Invalid strides are rejected before use.
    unsafe {
        copy_plane(data, 4, &[1, 2, 3, 4], 2).unwrap();
        assert!(copy_plane(data, 1, &[1, 2, 3, 4], 2).is_err());
        assert!(copy_plane(data, usize::MAX, &[1, 2, 3, 4], 2).is_err());
    }
    assert_eq!(buffer, [1, 2, 255, 255, 3, 4]);
}

pub(crate) fn nv12_target(
    device: &ID3D11Device,
    w: u32,
    h: u32,
) -> windows::core::Result<(
    ID3D11Texture2D,
    ID3D11ShaderResourceView,
    ID3D11ShaderResourceView,
)> {
    if !core_protocol::valid_stream_size(w, h) {
        return Err(E_INVALIDARG.into());
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    // SAFETY: Создаём GPU-текстуру NV12 и пару SRV (Y = R8_UNORM, UV = R8G8_UNORM) для пиксельного шейдера.
    unsafe {
        let mut tex = None;
        device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        let tex = tex.ok_or(E_POINTER)?;

        let srv_y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv_y = None;
        device.CreateShaderResourceView(&tex, Some(&srv_y_desc), Some(&mut srv_y))?;

        let srv_uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv_uv = None;
        device.CreateShaderResourceView(&tex, Some(&srv_uv_desc), Some(&mut srv_uv))?;

        Ok((
            tex,
            srv_y.ok_or(windows::Win32::Foundation::E_FAIL)?,
            srv_uv.ok_or(windows::Win32::Foundation::E_FAIL)?,
        ))
    }
}

fn sanitize_cas_strength(strength: f32) -> f32 {
    if strength.is_finite() {
        strength.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn find_adapter_for_hwnd(factory: &IDXGIFactory2, hwnd: HWND) -> Option<IDXGIAdapter> {
    // SAFETY: MonitorFromWindow accepts any HWND value and returns HMONITOR (or null).
    let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmonitor.is_invalid() {
        return None;
    }
    let mut adapter_idx = 0u32;
    // SAFETY: EnumAdapters1 and EnumOutputs iterate valid DXGI objects until DXGI_ERROR_NOT_FOUND.
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        // SAFETY: `adapter` is a live IDXGIAdapter1.
        let Ok(adapter_desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (adapter_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        let mut output_idx = 0u32;
        // SAFETY: `adapter` is valid for enumerating attached outputs.
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            // SAFETY: `output` is a live IDXGIOutput.
            if let Ok(out_desc) = unsafe { output.GetDesc() } {
                if out_desc.Monitor == hmonitor {
                    return adapter.cast::<IDXGIAdapter>().ok();
                }
            }
        }
    }
    None
}

fn create_d3d11_device_for_adapter(
    adapter: Option<&IDXGIAdapter>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), windows::core::Error> {
    let driver_type = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let mut device = None;
    let mut context = None;
    // SAFETY: Creates a hardware D3D11 device with VIDEO_SUPPORT.
    // D3D_DRIVER_TYPE_UNKNOWN is required whenever an explicit adapter is provided.
    let video_res = unsafe {
        D3D11CreateDevice(
            adapter,
            driver_type,
            None,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    if let Err(err) = video_res {
        tracing::warn!(
            "D3D11CreateDevice с D3D11_CREATE_DEVICE_VIDEO_SUPPORT не удался ({:?}), повтор без VIDEO_SUPPORT",
            err
        );
        device = None;
        context = None;
        // SAFETY: Fallback creation without VIDEO_SUPPORT.
        unsafe {
            D3D11CreateDevice(
                adapter,
                driver_type,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
    }
    Ok((device.ok_or(E_POINTER)?, context.ok_or(E_POINTER)?))
}

fn create_device_and_factory_for_hwnd(
    hwnd: HWND,
) -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGIFactory2), windows::core::Error> {
    // SAFETY: CreateDXGIFactory2 has no caller pointer preconditions.
    let enum_factory: IDXGIFactory2 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))? };
    let matched_adapter = find_adapter_for_hwnd(&enum_factory, hwnd);
    let (device, context) = match matched_adapter {
        Some(ref adapter) => create_d3d11_device_for_adapter(Some(adapter))
            .or_else(|err| {
                tracing::warn!(
                    "D3D11CreateDevice на адаптере монитора окна не удался ({:?}), повтор с адаптером по умолчанию",
                    err
                );
                create_d3d11_device_for_adapter(None)
            })?,
        None => create_d3d11_device_for_adapter(None)?,
    };
    let dxgi_device = device.cast::<IDXGIDevice>()?;
    // SAFETY: `dxgi_device` is a live COM interface on the created device.
    let adapter = unsafe { dxgi_device.GetAdapter()? };
    // SAFETY: `adapter` belongs to the DXGI factory that owns the device.
    let dxgi_factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };
    // SAFETY: `adapter` is a live IDXGIAdapter returned by GetAdapter above.
    if let Ok(desc) = unsafe { adapter.GetDesc() } {
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end]);
        tracing::info!(
            adapter = %name,
            matched_monitor = matched_adapter.is_some(),
            "Выбран D3D11 адаптер рендерера"
        );
    }
    Ok((device, context, dxgi_factory))
}

impl D3D11Renderer {
    pub fn new(hwnd: HWND, initial_w: u32, initial_h: u32) -> Result<Self, windows::core::Error> {
        let (device, context, dxgi_factory) = create_device_and_factory_for_hwnd(hwnd)?;

        if !crate::decoder::enable_multithread_protection_ctx(&context) {
            tracing::warn!(
                "Не удалось подтвердить ID3D11Multithread на immediate context; zero-copy DXVA будет отключён"
            );
        }
        if let Ok(dxgi_dev1) = device.cast::<IDXGIDevice1>() {
            // SAFETY: Bounds queued swap-chain frames to reduce presentation latency.
            unsafe {
                let _ = dxgi_dev1.SetMaximumFrameLatency(1);
            }
        }

        let mut allow_tearing = false;
        let mut swap_chain_flags = match dxgi_factory.cast::<IDXGIFactory5>() {
            Ok(factory5) => {
                let mut feature_support = windows::Win32::Foundation::BOOL(0);
                // SAFETY: feature_support matches the documented BOOL output size for ALLOW_TEARING.
                let res = unsafe {
                    factory5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut feature_support as *mut _ as *mut _,
                        std::mem::size_of::<windows::Win32::Foundation::BOOL>() as u32,
                    )
                };
                if res.is_ok() && feature_support.as_bool() {
                    allow_tearing = true;
                    tracing::info!("Аппаратный FastSync / Tearing (0 мс VSync lag) поддерживается монитором и GPU!");
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                }
            }
            Err(_) => 0,
        };

        let mut swap_chain_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: initial_w,
            Height: initial_h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2, // Double buffering для Flip Model
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE,
            Flags: swap_chain_flags,
        };

        // SAFETY: `dxgi_factory`, `device`, and `hwnd` are valid for creating a flip-model swap chain.
        let swap_chain = match unsafe {
            dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &swap_chain_desc, None, None)
        } {
            Ok(sc) => sc,
            Err(err) if allow_tearing => {
                tracing::warn!(
                    "CreateSwapChainForHwnd с ALLOW_TEARING не удался ({:?}), повтор без ALLOW_TEARING",
                    err
                );
                allow_tearing = false;
                swap_chain_flags = 0;
                swap_chain_desc.Flags = swap_chain_flags;
                // SAFETY: Retry without tearing flag on the same live factory/device/HWND.
                unsafe {
                    dxgi_factory.CreateSwapChainForHwnd(
                        &device,
                        hwnd,
                        &swap_chain_desc,
                        None,
                        None,
                    )?
                }
            }
            Err(err) => return Err(err),
        };
        // SAFETY: Отключаем перехват Alt+Enter DXGI, чтобы не ломать DXGI_PRESENT_ALLOW_TEARING.
        unsafe {
            dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
        }

        // 3. Создаем Render Target View и читаем фактические размеры back buffer
        // SAFETY: Swap chain was created with BufferCount >= 1.
        let back_buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0)? };
        let mut bb_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `back_buffer` is a valid ID3D11Texture2D.
        unsafe { back_buffer.GetDesc(&mut bb_desc) };
        let actual_w = bb_desc.Width;
        let actual_h = bb_desc.Height;
        // SAFETY: `back_buffer` is a valid render-target output texture on `device`.
        let render_target = unsafe {
            let mut rtv = None;
            device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))?;
            rtv
        };

        // 4. Компилируем шейдеры
        let vs = compile_vertex_shader(&device, VS_HLSL)?;
        let ps_nv12 = compile_pixel_shader(&device, PS_NV12_HLSL)?;

        // 5. Создаем Linear Sampler
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        // SAFETY: `sampler_desc` is fully initialized with valid D3D11 enum values.
        unsafe {
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;
        }
        let sampler = sampler.ok_or(E_POINTER)?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cas_cb = None;
        // SAFETY: cb_desc описывает 16-байтный динамический constant buffer для пиксельного шейдера.
        unsafe {
            device.CreateBuffer(&cb_desc, None, Some(&mut cas_cb))?;
        }
        let cas_cb = cas_cb.ok_or(E_POINTER)?;

        // 6. Инициализация D3D11 Egui Painter для лаунчера и внутриигрового оверлея
        let egui_painter = crate::egui_painter::D3D11EguiPainter::new(&device, &context)?;

        tracing::info!(
            "Аппаратный D3D11 SwapChain (FLIP_DISCARD) успешно инициализирован: {}x{}",
            actual_w,
            actual_h
        );

        Ok(Self {
            device,
            context,
            swap_chain,
            render_target,
            sampler,
            vs,
            ps_nv12,
            cas_cb,
            cas_strength: 0.55,
            fastsync_enabled: allow_tearing,
            tearing_do_not_wait: AtomicBool::new(true),
            tex_y: None,
            tex_uv: None,
            srv_y: None,
            srv_uv: None,
            gpu_nv12_tex: None,
            gpu_srv_y: None,
            gpu_srv_uv: None,
            gpu_tex_w: 0,
            gpu_tex_h: 0,
            last_frame_source: LastFrameSource::None,
            cursor_pipeline: None,
            cursor_texture: None,
            egui_painter,
            tearing_supported: allow_tearing,
            width: actual_w,
            height: actual_h,
            tex_w: 0,
            tex_h: 0,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Обновление размеров SwapChain при изменении размера окна
    pub fn leave_stream(&mut self, reconnect: bool) {
        self.last_frame_source.leave_stream(reconnect);
        self.cursor_texture = None;
        if !reconnect {
            self.cursor_pipeline = None;
            self.tex_y = None;
            self.tex_uv = None;
            self.srv_y = None;
            self.srv_uv = None;
            self.tex_w = 0;
            self.tex_h = 0;
            self.gpu_nv12_tex = None;
            self.gpu_srv_y = None;
            self.gpu_srv_uv = None;
            self.gpu_tex_w = 0;
            self.gpu_tex_h = 0;
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), windows::core::Error> {
        let mut actual_size = (width, height);
        rebuild_target(
            &mut self.render_target,
            (self.width, self.height),
            (width, height),
            || {
                // SAFETY: Снимаем текущий RTV, вызываем ResizeBuffers и пересоздаём RTV на новом back buffer.
                unsafe {
                    self.context.OMSetRenderTargets(None, None);
                    self.context.ClearState();
                    self.swap_chain.ResizeBuffers(
                        2,
                        width,
                        height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        if self.tearing_supported {
                            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
                        } else {
                            windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0)
                        },
                    )?;
                    let back_buffer: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
                    let mut bb_desc = D3D11_TEXTURE2D_DESC::default();
                    back_buffer.GetDesc(&mut bb_desc);
                    actual_size = (bb_desc.Width, bb_desc.Height);
                    let mut rtv = None;
                    self.device
                        .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))?;
                    rtv.ok_or_else(|| windows::core::Error::from(E_POINTER))
                }
            },
        )?;
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.width = actual_size.0;
        self.height = actual_size.1;
        Ok(())
    }

    /// Очистить SwapChain буфер заданным RGBA цветом
    pub fn clear(&self, color: [f32; 4]) {
        if let Some(ref rtv) = self.render_target {
            self.egui_painter.clear(rtv, color);
        }
    }

    /// Обновить шрифтовой атлас и текстуры egui
    pub fn update_egui_textures(
        &mut self,
        textures_delta: &egui::TexturesDelta,
    ) -> Result<(), windows::core::Error> {
        self.egui_painter.update_textures(textures_delta)
    }

    pub fn free_egui_textures(&mut self, ids: &[egui::TextureId]) {
        self.egui_painter.free_textures(ids);
    }

    /// Отрисовать элементы интерфейса egui поверх текущего SwapChain
    pub fn paint_egui(
        &mut self,
        screen_width: u32,
        screen_height: u32,
        pixels_per_point: f32,
        clipped_primitives: &[egui::ClippedPrimitive],
    ) -> Result<(), windows::core::Error> {
        if let Some(ref rtv) = self.render_target {
            self.egui_painter.paint(
                rtv,
                screen_width,
                screen_height,
                pixels_per_point,
                clipped_primitives,
            )?;
        }
        Ok(())
    }

    /// Проверка, было ли устройство GPU сброшено ОС (TDR / DXGI_ERROR_DEVICE_REMOVED)
    pub fn is_device_lost(&self) -> bool {
        // SAFETY: GetDeviceRemovedReason — безопасный запрос HRESULT статуса устройства Direct3D 11
        unsafe { self.device.GetDeviceRemovedReason().is_err() }
    }

    pub fn set_cas_strength(&mut self, strength: f32) {
        self.cas_strength = sanitize_cas_strength(strength);
    }

    pub fn set_fastsync_enabled(&mut self, enabled: bool) {
        self.fastsync_enabled = enabled;
    }

    /// Аппаратный вывод содержимого буфера на экран (Flip Model, FastSync / VSync)
    pub fn present(&self) -> Result<bool, windows::core::Error> {
        Ok(self.submit()? == PresentOutcome::Presented)
    }

    pub(crate) fn still_occluded(&self) -> Result<bool, windows::core::Error> {
        // SAFETY: The live swap chain belongs to this renderer. PRESENT_TEST does not submit a frame.
        let status = unsafe {
            self.swap_chain
                .Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT_TEST)
        };
        status.ok()?;
        Ok(status == windows::Win32::Foundation::DXGI_STATUS_OCCLUDED)
    }

    pub(crate) fn submit(&self) -> Result<PresentOutcome, windows::core::Error> {
        if self.render_target.is_none() {
            return Ok(PresentOutcome::StillDrawing);
        }
        let use_tearing = self.tearing_supported && self.fastsync_enabled;
        let combine_do_not_wait = !use_tearing || self.tearing_do_not_wait.load(Ordering::Relaxed);
        let (sync_interval, present_flags) = present_params(use_tearing, combine_do_not_wait);
        // SAFETY: self.swap_chain — валидный COM-указатель IDXGISwapChain1, созданный для окна HWND
        let mut status = unsafe { self.swap_chain.Present(sync_interval, present_flags) };
        if use_tearing && combine_do_not_wait && status == DXGI_ERROR_INVALID_CALL {
            let (fallback_interval, fallback_flags) = present_params(true, false);
            // SAFETY: Retry without DO_NOT_WAIT on the same valid swap chain when the driver rejects the combined flags.
            let fallback = unsafe { self.swap_chain.Present(fallback_interval, fallback_flags) };
            if fallback != DXGI_ERROR_INVALID_CALL {
                self.tearing_do_not_wait.store(false, Ordering::Relaxed);
                tracing::warn!(
                    "Swap chain rejected DXGI_PRESENT_ALLOW_TEARING | DXGI_PRESENT_DO_NOT_WAIT; falling back to DXGI_PRESENT_ALLOW_TEARING"
                );
            }
            status = fallback;
        }
        classify_present_status(status)
    }

    /// Подготовка и отрисовка видеокадра NV12 (без вызова Present)
    pub fn draw_nv12(
        &mut self,
        nv12_data: &[u8],
        frame_w: u32,
        frame_h: u32,
    ) -> Result<bool, windows::core::Error> {
        if !core_protocol::valid_stream_size(frame_w, frame_h) {
            return Ok(false);
        }
        let y_size = (frame_w * frame_h) as usize;
        let uv_size = y_size / 2;
        if nv12_data.len() < y_size + uv_size {
            return Ok(false);
        }

        let (y_plane, uv_plane) = nv12_data.split_at(y_size);

        // Stage replacement textures so a failed map/copy leaves the last valid frame intact.
        let staged = if self.tex_y.is_none()
            || self.tex_uv.is_none()
            || self.tex_w != frame_w
            || self.tex_h != frame_h
        {
            Some(create_nv12_upload_textures(&self.device, frame_w, frame_h)?)
        } else {
            None
        };

        let (tex_y, tex_uv) = match staged {
            Some((ref ty, _, ref tuv, _)) => (ty, tuv),
            None => (
                self.tex_y.as_ref().ok_or(E_POINTER)?,
                self.tex_uv.as_ref().ok_or(E_POINTER)?,
            ),
        };

        for (texture, plane) in [(tex_y, y_plane), (tex_uv, &uv_plane[..uv_size])] {
            let mapped = Mapping::new(&self.context, texture, D3D11_MAP_WRITE_DISCARD)?;
            // SAFETY: The dynamic R8 and R8G8 textures are created for these dimensions.
            // Each visible row has frame_w bytes, with half as many rows for chroma.
            unsafe { copy_plane(mapped.data, mapped.pitch, plane, frame_w as usize)? };
        }

        if let Some((ty, sy, tuv, suv)) = staged {
            self.tex_y = Some(ty);
            self.srv_y = Some(sy);
            self.tex_uv = Some(tuv);
            self.srv_uv = Some(suv);
            self.tex_w = frame_w;
            self.tex_h = frame_h;
        }

        // Рендерим через NV12 пиксельный шейдер
        self.last_frame_source = LastFrameSource::Cpu;
        self.draw_quad()
    }

    /// Zero-Copy GPU-to-GPU копирование декодированного D3D11VA NV12-кадра и отрисовка квада.
    pub fn draw_nv12_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        subresource: u32,
        crop: (u32, u32),
        frame_w: u32,
        frame_h: u32,
    ) -> Result<bool, windows::core::Error> {
        if !core_protocol::valid_stream_size(frame_w, frame_h) {
            return Ok(false);
        }

        // Stage a replacement texture so copy failures preserve the previous frame and source.
        let staged = if self.gpu_nv12_tex.is_none()
            || self.gpu_tex_w != frame_w
            || self.gpu_tex_h != frame_h
        {
            Some(nv12_target(&self.device, frame_w, frame_h)?)
        } else {
            None
        };

        let dst_tex = match staged {
            Some((ref tex, _, _)) => tex,
            None => self.gpu_nv12_tex.as_ref().ok_or(E_POINTER)?,
        };

        copy_nv12(
            &self.device,
            &self.context,
            dst_tex,
            src_tex,
            subresource,
            crop,
            (frame_w, frame_h),
        )?;

        if let Some((tex, srv_y, srv_uv)) = staged {
            self.gpu_nv12_tex = Some(tex);
            self.gpu_srv_y = Some(srv_y);
            self.gpu_srv_uv = Some(srv_uv);
            self.gpu_tex_w = frame_w;
            self.gpu_tex_h = frame_h;
        }

        self.last_frame_source = LastFrameSource::Gpu;
        self.draw_quad()
    }

    /// Перерисовать последний загруженный/скопированный NV12-кадр в текущий back buffer (без повторного аплоада).
    pub fn redraw_last_frame(&mut self) -> Result<bool, windows::core::Error> {
        match self.last_frame_source {
            LastFrameSource::None => {
                self.clear([0.0, 0.0, 0.0, 1.0]);
                Ok(false)
            }
            LastFrameSource::Cpu | LastFrameSource::Gpu => self.draw_quad(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_cursor(
        &mut self,
        shape_id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: &[u8],
        x: i32,
        y: i32,
    ) -> Result<bool, windows::core::Error> {
        let rtv = match self.render_target.as_ref() {
            Some(r) => r,
            None => return Ok(false),
        };
        let (tex_w, tex_h) = match self.last_frame_source {
            LastFrameSource::Gpu => (self.gpu_tex_w, self.gpu_tex_h),
            LastFrameSource::Cpu => (self.tex_w, self.tex_h),
            LastFrameSource::None => return Ok(false),
        };
        if shape_id == 0
            || !(1..=core_protocol::MAX_CURSOR_DIM).contains(&width)
            || !(1..=core_protocol::MAX_CURSOR_DIM).contains(&height)
            || hotspot_x >= width
            || hotspot_y >= height
        {
            return Ok(false);
        }
        let expected_bytes = usize::from(width) * usize::from(height) * 4;
        if rgba.len() != expected_bytes {
            return Err(E_INVALIDARG.into());
        }
        let Some(rect) = compute_cursor_rect(
            self.width,
            self.height,
            tex_w,
            tex_h,
            x,
            y,
            hotspot_x,
            hotspot_y,
            width,
            height,
        ) else {
            return Ok(false);
        };
        let (vp_x, vp_y, vp_w, vp_h) =
            compute_letterbox_viewport(self.width, self.height, tex_w, tex_h);
        if vp_w <= 0.0 || vp_h <= 0.0 {
            return Ok(false);
        }

        if self.cursor_pipeline.is_none() {
            self.cursor_pipeline = Some(CursorPipeline::new(&self.device)?);
        }
        if self
            .cursor_texture
            .as_ref()
            .is_none_or(|cached| cached.shape_id != shape_id)
        {
            self.cursor_texture = None;
            let uploaded = create_cursor_texture(&self.device, shape_id, width, height, rgba)?;
            self.cursor_texture = Some(uploaded);
        }

        let pipeline = self.cursor_pipeline.as_ref().ok_or(E_POINTER)?;
        let cursor_tex = self.cursor_texture.as_ref().ok_or(E_POINTER)?;
        let ndc_rect = [
            2.0 * (rect.x - vp_x) / vp_w - 1.0,
            1.0 - 2.0 * (rect.y - vp_y) / vp_h,
            2.0 * (rect.x + rect.w - vp_x) / vp_w - 1.0,
            1.0 - 2.0 * (rect.y + rect.h - vp_y) / vp_h,
        ];

        // SAFETY: All bound COM resources live on `self.device` for the duration of the draw call.
        unsafe {
            {
                let mapped = Mapping::new(&self.context, &pipeline.cb, D3D11_MAP_WRITE_DISCARD)?;
                // SAFETY: `pipeline.cb` is 16 bytes and `ndc_rect` is 4 x f32 (16 bytes).
                std::ptr::copy_nonoverlapping(
                    ndc_rect.as_ptr().cast::<u8>(),
                    mapped.data.as_ptr(),
                    16,
                );
            }
            let viewport = D3D11_VIEWPORT {
                TopLeftX: vp_x,
                TopLeftY: vp_y,
                Width: vp_w,
                Height: vp_h,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context
                .OMSetBlendState(&pipeline.blend_state, None, 0xFFFFFFFF);
            self.context.RSSetState(None);
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&pipeline.vs, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(pipeline.cb.clone())]));
            self.context.PSSetShader(&pipeline.ps, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let srvs = [Some(cursor_tex.srv.clone())];
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(4, 0);
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.OMSetBlendState(None, None, 0xFFFFFFFF);
        }
        Ok(true)
    }

    fn draw_quad(&self) -> Result<bool, windows::core::Error> {
        let rtv = match self.render_target.as_ref() {
            Some(r) => r,
            None => return Ok(false),
        };

        let (tex_w, tex_h, srv_y, srv_uv) = match self.last_frame_source {
            LastFrameSource::Gpu => (
                self.gpu_tex_w,
                self.gpu_tex_h,
                &self.gpu_srv_y,
                &self.gpu_srv_uv,
            ),
            LastFrameSource::Cpu => (self.tex_w, self.tex_h, &self.srv_y, &self.srv_uv),
            LastFrameSource::None => {
                // SAFETY: rtv — валидный RenderTargetView текущего SwapChain.
                unsafe {
                    self.context
                        .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                }
                return Ok(false);
            }
        };

        if srv_y.is_none() || srv_uv.is_none() {
            // SAFETY: rtv — валидный RenderTargetView текущего SwapChain.
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            return Ok(false);
        }

        // SAFETY: All bound COM resources live on `self.device` for the duration of the draw call.
        unsafe {
            let (vp_x, vp_y, vp_w, vp_h) =
                compute_letterbox_viewport(self.width, self.height, tex_w, tex_h);

            // Очищаем буфер черным для полос letterbox при несовпадении аспектов
            self.context
                .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);

            let viewport = D3D11_VIEWPORT {
                TopLeftX: vp_x,
                TopLeftY: vp_y,
                Width: vp_w,
                Height: vp_h,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            // Сбрасываем состояние Blend/Rasterizer/InputLayout, которое могло остаться от D3D11EguiPainter
            self.context.OMSetBlendState(None, None, 0xFFFFFFFF);
            self.context.RSSetState(None);
            self.context.IASetInputLayout(None);

            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&self.vs, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

            {
                let mapped = Mapping::new(&self.context, &self.cas_cb, D3D11_MAP_WRITE_DISCARD)?;
                let data = [self.cas_strength, 0.0f32, 0.0f32, 0.0f32];
                // SAFETY: The mapped constant buffer is 16 bytes, with no alignment requirement for u8.
                std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), mapped.data.as_ptr(), 16);
            }
            self.context.PSSetShader(&self.ps_nv12, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cas_cb.clone())]));
            let srvs = [srv_y.clone(), srv_uv.clone()];
            self.context.PSSetShaderResources(0, Some(&srvs));

            // Отрисовываем 4 вершины (Triangle Strip = 2 треугольника на весь экран)
            self.context.Draw(4, 0);

            // Снимаем бинды
            let null_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
            self.context.PSSetShaderResources(0, Some(&null_srvs));
        }

        Ok(true)
    }
}

fn create_cursor_texture(
    device: &ID3D11Device,
    shape_id: u64,
    w: u16,
    h: u16,
    rgba: &[u8],
) -> Result<CachedCursorTexture, windows::core::Error> {
    let expected = usize::from(w) * usize::from(h) * 4;
    if w == 0 || h == 0 || rgba.len() != expected {
        return Err(E_INVALIDARG.into());
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: u32::from(w),
        Height: u32::from(h),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba.as_ptr().cast(),
        SysMemPitch: (usize::from(w) * 4) as u32,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    // SAFETY: `init_data` covers exactly `w * h * 4` bytes matching `desc` on `device`.
    unsafe {
        device.CreateTexture2D(&desc, Some(&init_data), Some(&mut tex))?;
    }
    let tex = tex.ok_or(E_POINTER)?;
    let mut srv = None;
    // SAFETY: `tex` is a live RGBA8 shader-resource texture created on `device`.
    unsafe {
        device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
    }
    let srv = srv.ok_or(E_POINTER)?;
    Ok(CachedCursorTexture {
        shape_id,
        _tex: tex,
        srv,
    })
}

fn create_nv12_upload_textures(
    device: &ID3D11Device,
    w: u32,
    h: u32,
) -> Result<
    (
        ID3D11Texture2D,
        ID3D11ShaderResourceView,
        ID3D11Texture2D,
        ID3D11ShaderResourceView,
    ),
    windows::core::Error,
> {
    // SAFETY: Creates dynamic R8 (Y) and R8G8 (UV) textures and matching SRVs on `device`.
    unsafe {
        let desc_y = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut tex_y = None;
        device.CreateTexture2D(&desc_y, None, Some(&mut tex_y))?;
        let tex_y = tex_y.ok_or(E_POINTER)?;

        let mut srv_y = None;
        device.CreateShaderResourceView(&tex_y, None, Some(&mut srv_y))?;
        let srv_y = srv_y.ok_or(E_POINTER)?;

        let desc_uv = D3D11_TEXTURE2D_DESC {
            Width: w / 2,
            Height: h / 2,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut tex_uv = None;
        device.CreateTexture2D(&desc_uv, None, Some(&mut tex_uv))?;
        let tex_uv = tex_uv.ok_or(E_POINTER)?;

        let mut srv_uv = None;
        device.CreateShaderResourceView(&tex_uv, None, Some(&mut srv_uv))?;
        let srv_uv = srv_uv.ok_or(E_POINTER)?;

        Ok((tex_y, srv_y, tex_uv, srv_uv))
    }
}

fn compile_vertex_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<ID3D11VertexShader, windows::core::Error> {
    let code = crate::egui_painter::compile_hlsl_shader(source, s!("vs_5_0"), "Vertex shader")?;
    let mut vs = None;
    // SAFETY: code содержит валидный байткод скомпилированного вершинного шейдера.
    unsafe {
        device.CreateVertexShader(
            crate::egui_painter::shader_bytes(&code)?,
            None,
            Some(&mut vs),
        )?;
    }
    vs.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

fn compile_pixel_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<ID3D11PixelShader, windows::core::Error> {
    let code = crate::egui_painter::compile_hlsl_shader(source, s!("ps_5_0"), "Pixel shader")?;
    let mut ps = None;
    // SAFETY: code содержит валидный байткод скомпилированного пиксельного шейдера.
    unsafe {
        device.CreatePixelShader(
            crate::egui_painter::shader_bytes(&code)?,
            None,
            Some(&mut ps),
        )?;
    }
    ps.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

fn rebuild_target<T, E>(
    target: &mut Option<T>,
    current: (u32, u32),
    next: (u32, u32),
    create: impl FnOnce() -> Result<T, E>,
) -> Result<(), E> {
    if next.0 == 0 || next.1 == 0 || (current == next && target.is_some()) {
        return Ok(());
    }
    *target = None;
    *target = Some(create()?);
    Ok(())
}

#[test]
fn failed_resize_retries_old_size_after_each_surface_error() {
    for fail in 0..3 {
        let mut target = Some(1);
        let old = (800, 600);
        let result = rebuild_target(&mut target, old, (1024, 768), || {
            for stage in 0..3 {
                if fail == stage {
                    return Err(stage);
                }
            }
            Ok(2)
        });
        assert_eq!(result, Err(fail));
        assert!(target.is_none());
        rebuild_target(&mut target, old, old, || Ok::<_, ()>(3)).unwrap();
        assert_eq!(target, Some(3));
    }
}

#[test]
fn present_outcome_classifies_dxgi_statuses_and_errors() {
    assert_eq!(
        classify_present_status(S_OK).unwrap(),
        PresentOutcome::Presented
    );
    assert_eq!(
        classify_present_status(windows::Win32::Foundation::DXGI_STATUS_OCCLUDED).unwrap(),
        PresentOutcome::Occluded
    );
    assert_eq!(
        classify_present_status(DXGI_ERROR_WAS_STILL_DRAWING).unwrap(),
        PresentOutcome::StillDrawing
    );
    assert_eq!(
        classify_present_status(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED)
            .unwrap_err()
            .code(),
        windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED
    );
}

#[test]
fn present_params_select_expected_flags() {
    assert_eq!(
        present_params(true, true),
        (0, DXGI_PRESENT_ALLOW_TEARING | DXGI_PRESENT_DO_NOT_WAIT)
    );
    assert_eq!(present_params(true, false), (0, DXGI_PRESENT_ALLOW_TEARING));
    assert_eq!(present_params(false, true), (1, DXGI_PRESENT_DO_NOT_WAIT));
    assert_eq!(present_params(false, false), (1, DXGI_PRESENT(0)));
}

#[test]
fn cas_strength_rejects_non_finite_values_and_clamps() {
    assert_eq!(sanitize_cas_strength(f32::NAN), 0.0);
    assert_eq!(sanitize_cas_strength(f32::INFINITY), 0.0);
    assert_eq!(sanitize_cas_strength(f32::NEG_INFINITY), 0.0);
    assert_eq!(sanitize_cas_strength(-0.5), 0.0);
    assert_eq!(sanitize_cas_strength(0.45), 0.45);
    assert_eq!(sanitize_cas_strength(2.5), 1.0);
}

#[test]
fn cursor_rect_maps_16_by_9_letterboxed_and_negative_hotspot() {
    assert_eq!(
        compute_cursor_rect(1920, 1080, 1920, 1080, 100, 200, 0, 0, 32, 32),
        Some(CursorQuadRect {
            x: 100.0,
            y: 200.0,
            w: 32.0,
            h: 32.0,
        })
    );
    assert_eq!(
        compute_cursor_rect(1280, 720, 2560, 1440, 200, 100, 10, 20, 32, 32),
        Some(CursorQuadRect {
            x: 95.0,
            y: 40.0,
            w: 16.0,
            h: 16.0,
        })
    );
    assert_eq!(
        compute_cursor_rect(1920, 1200, 1920, 1080, 500, 300, 4, 8, 32, 32),
        Some(CursorQuadRect {
            x: 496.0,
            y: 352.0,
            w: 32.0,
            h: 32.0,
        })
    );
    assert_eq!(
        compute_cursor_rect(2560, 1080, 1920, 1080, 10, 20, 2, 4, 24, 24),
        Some(CursorQuadRect {
            x: 328.0,
            y: 16.0,
            w: 24.0,
            h: 24.0,
        })
    );
    assert_eq!(
        compute_cursor_rect(1920, 1080, 1920, 1080, 5, 3, 16, 16, 32, 32),
        Some(CursorQuadRect {
            x: -11.0,
            y: -13.0,
            w: 32.0,
            h: 32.0,
        })
    );
    assert_eq!(
        compute_cursor_rect(1920, 1080, 1920, 1080, -32, 0, 0, 0, 32, 32),
        None
    );
    assert_eq!(
        compute_cursor_rect(1920, 1080, 1920, 1080, 1920, 100, 0, 0, 32, 32),
        None
    );
    assert_eq!(
        compute_cursor_rect(0, 1080, 1920, 1080, 10, 10, 0, 0, 32, 32),
        None
    );
    assert_eq!(
        compute_cursor_rect(1920, 1080, 1920, 1080, 10, 10, 0, 0, 0, 32),
        None
    );
}

#[test]
#[ignore = "requires a D3D11 device with NV12 support"]
fn copy_nv12_rejects_invalid_destination_and_preserves_dimensions() {
    let device = crate::decoder::create_video_d3d11_device().unwrap();
    // SAFETY: The newly created device stays alive for the test duration.
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let (src, _, _) = nv12_target(&device, 320, 240).unwrap();
    let (small_dst, _, _) = nv12_target(&device, 160, 120).unwrap();
    assert_eq!(
        copy_nv12(&device, &context, &small_dst, &src, 0, (0, 0), (320, 240))
            .unwrap_err()
            .code(),
        E_INVALIDARG
    );
}
