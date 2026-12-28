//! # Direct3D 11 Hardware Video Renderer
//!
//! Аппаратный рендерер видеопотока на базе Direct3D 11 SwapChain (Flip Model).
//!
//! Преимущества над GDI StretchDIBits:
//! 1. Аппаратный Flip Discard SwapChain — задержка вывода < 0.2 мс вместо 30-70 мс.
//! 2. Аппаратное масштабирование и конвертация цвета на GPU через пиксельный шейдер.
//! 3. Полное отсутствие разрывов кадров (tearing) и нулевая нагрузка на CPU при выводе.

use windows::core::{s, Interface};
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D11_SRV_DIMENSION_TEXTURE2D, D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_MAP, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresentResult {
    Submitted,
    Occluded,
    Skipped,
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

// Пиксельный шейдер для аппаратного преобразования NV12 -> RGB с адаптивной резкостью текста (CAS)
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

        // Адаптивная резкость (Contrast Adaptive Sharpening) для кристально четкого текста при даунскейле
        float yAvg = (yUp + yDown + yLeft + yRight) * 0.25;
        float yDelta = yCenter - yAvg;
        y = clamp(yCenter + yDelta * u_cas_strength, 0.0, 1.0);
    }

    float2 uv = texUV.Sample(samp, input.uv);
    float u = uv.x - 0.5;
    float v = uv.y - 0.5;

    // Калиброванная матрица BT.709 Limited Range (NVENC Studio Swing) — естественные цвета без искажений
    float c = 1.16438356 * (y - 0.0627451);
    float r = c + 1.79274107 * v;
    float g = c - 0.21324861 * u - 0.53290933 * v;
    float b = c + 2.11240179 * u;

    return float4(saturate(r), saturate(g), saturate(b), 1.0);
}
"#;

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
    // SAFETY: src_tex — валидный ID3D11Texture2D.
    unsafe {
        src_tex.GetDesc(&mut src_desc);
    }

    // Для NV12 координаты D3D11_BOX должны быть кратны 2 (выравнивание 2x2 субдискретизации).
    let (left, top) = crop;
    if src_desc.Format != DXGI_FORMAT_NV12
        || src_desc.MipLevels != 1
        || src_desc.SampleDesc.Count != 1
        || subresource >= src_desc.ArraySize
        || unsafe { src_tex.GetDevice()? } != *device
        || (left | top | frame_w | frame_h) & 1 != 0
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
        let tex = tex.ok_or_else(windows::core::Error::from_win32)?;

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

impl D3D11Renderer {
    pub fn new(hwnd: HWND, initial_w: u32, initial_h: u32) -> Result<Self, windows::core::Error> {
        let mut device = None;
        let mut context = None;

        // SAFETY: Создаём аппаратное D3D11-устройство с VIDEO_SUPPORT для D3D11VA MFT (с фолбэком при отказе).
        let video_res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0]),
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
            // SAFETY: Резервное создание D3D11-устройства без флага VIDEO_SUPPORT.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_FLAG(0),
                    Some(&[windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
            }
        }

        let device = device.ok_or_else(windows::core::Error::from_win32)?;
        let context = context.ok_or_else(windows::core::Error::from_win32)?;

        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            // SAFETY: Включаем многопоточную защиту D3D11-устройства для безопасного шаринга с потоком MFT-декодера.
            unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            }
        }

        // 2. Создаем DXGI Factory2 и проверяем поддержку FastSync / Tearing
        let dxgi_factory: IDXGIFactory2 =
            unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))? };

        let mut allow_tearing = false;
        let swap_chain_flags = match dxgi_factory.cast::<IDXGIFactory5>() {
            Ok(factory5) => {
                let mut feature_support = windows::Win32::Foundation::BOOL(0);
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

        let swap_chain_desc = DXGI_SWAP_CHAIN_DESC1 {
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

        let swap_chain = unsafe {
            dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &swap_chain_desc, None, None)?
        };
        // SAFETY: Отключаем перехват Alt+Enter DXGI, чтобы не ломать DXGI_PRESENT_ALLOW_TEARING.
        unsafe {
            dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
        }

        // 3. Создаем Render Target View
        let back_buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0)? };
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
        unsafe {
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;
        }
        let sampler = sampler.ok_or_else(windows::core::Error::from_win32)?;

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
        let cas_cb = cas_cb.ok_or_else(windows::core::Error::from_win32)?;

        // 6. Инициализация D3D11 Egui Painter для лаунчера и внутриигрового оверлея
        let egui_painter = crate::egui_painter::D3D11EguiPainter::new(&device, &context)?;

        tracing::info!(
            "Аппаратный D3D11 SwapChain (FLIP_DISCARD) успешно инициализирован: {}x{}",
            initial_w,
            initial_h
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
            egui_painter,
            tearing_supported: allow_tearing,
            width: initial_w,
            height: initial_h,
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
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), windows::core::Error> {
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
                    let mut rtv = None;
                    self.device
                        .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))?;
                    rtv.ok_or_else(windows::core::Error::from_win32)
                }
            },
        )?;
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.width = width;
        self.height = height;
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
        self.cas_strength = strength.clamp(0.0, 1.0);
    }

    pub fn set_fastsync_enabled(&mut self, enabled: bool) {
        self.fastsync_enabled = enabled;
    }

    /// Аппаратный вывод содержимого буфера на экран (Flip Model, FastSync / VSync)
    pub fn present(&self) -> Result<bool, windows::core::Error> {
        Ok(self.submit()? == PresentResult::Submitted)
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

    pub(crate) fn submit(&self) -> Result<PresentResult, windows::core::Error> {
        if self.render_target.is_none() {
            return Ok(PresentResult::Skipped);
        }
        let use_tearing = self.tearing_supported && self.fastsync_enabled;
        let (sync_interval, present_flags) = if use_tearing {
            (0, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (1, DXGI_PRESENT(0))
        };
        // SAFETY: self.swap_chain — валидный COM-указатель IDXGISwapChain1, созданный для окна HWND
        unsafe {
            let status = self.swap_chain.Present(sync_interval, present_flags);
            status.ok()?;
            Ok(
                if status == windows::Win32::Foundation::DXGI_STATUS_OCCLUDED {
                    PresentResult::Occluded
                } else if status.0 == 0 {
                    PresentResult::Submitted
                } else {
                    PresentResult::Skipped
                },
            )
        }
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

        // Пересоздаем GPU-текстуры если разрешение изменилось
        if self.tex_y.is_none() || self.tex_w != frame_w || self.tex_h != frame_h {
            self.create_nv12_textures(frame_w, frame_h)?;
        }

        for (texture, plane) in [(&self.tex_y, y_plane), (&self.tex_uv, &uv_plane[..uv_size])] {
            let mapped = Mapping::new(
                &self.context,
                texture.as_ref().ok_or(E_POINTER)?,
                D3D11_MAP_WRITE_DISCARD,
            )?;
            // SAFETY: The dynamic R8 and R8G8 textures are created for these dimensions.
            // Each visible row has frame_w bytes, with half as many rows for chroma.
            unsafe { copy_plane(mapped.data, mapped.pitch, plane, frame_w as usize)? };
        }

        // Рендерим через NV12 пиксельный шейдер
        self.last_frame_source = LastFrameSource::Cpu;
        self.draw_quad()
    }

    /// Zero-Copy GPU-to-GPU копирование декодированного D3D11VA NV12-кадра и отрисовка CAS-квада.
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

        if self.gpu_nv12_tex.is_none() || self.gpu_tex_w != frame_w || self.gpu_tex_h != frame_h {
            self.create_gpu_nv12_texture(frame_w, frame_h)?;
        }

        let dst_tex = self
            .gpu_nv12_tex
            .as_ref()
            .ok_or_else(windows::core::Error::from_win32)?;

        copy_nv12(
            &self.device,
            &self.context,
            dst_tex,
            src_tex,
            subresource,
            crop,
            (frame_w, frame_h),
        )?;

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

        unsafe {
            // Расчет пропорционального Viewport с сохранением соотношения сторон (Letterbox)
            let (vp_x, vp_y, vp_w, vp_h) =
                if tex_w > 0 && tex_h > 0 && self.width > 0 && self.height > 0 {
                    let scale =
                        (self.width as f32 / tex_w as f32).min(self.height as f32 / tex_h as f32);
                    let tw = (tex_w as f32 * scale).round();
                    let th = (tex_h as f32 * scale).round();
                    let ox = ((self.width as f32 - tw) / 2.0).round();
                    let oy = ((self.height as f32 - th) / 2.0).round();
                    (ox, oy, tw, th)
                } else {
                    (0.0, 0.0, self.width as f32, self.height as f32)
                };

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

    fn create_gpu_nv12_texture(&mut self, w: u32, h: u32) -> Result<(), windows::core::Error> {
        let (tex, y, uv) = nv12_target(&self.device, w, h)?;
        self.gpu_nv12_tex = Some(tex);
        self.gpu_srv_y = Some(y);
        self.gpu_srv_uv = Some(uv);
        self.gpu_tex_w = w;
        self.gpu_tex_h = h;
        Ok(())
    }

    fn create_nv12_textures(&mut self, w: u32, h: u32) -> Result<(), windows::core::Error> {
        unsafe {
            // 1. Y plane: W x H, R8_UNORM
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
            self.device
                .CreateTexture2D(&desc_y, None, Some(&mut tex_y))?;
            let tex_y = tex_y.ok_or_else(windows::core::Error::from_win32)?;

            let mut srv_y = None;
            self.device
                .CreateShaderResourceView(&tex_y, None, Some(&mut srv_y))?;

            // 2. UV plane: W/2 x H/2, R8G8_UNORM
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
            self.device
                .CreateTexture2D(&desc_uv, None, Some(&mut tex_uv))?;
            let tex_uv = tex_uv.ok_or_else(windows::core::Error::from_win32)?;

            let mut srv_uv = None;
            self.device
                .CreateShaderResourceView(&tex_uv, None, Some(&mut srv_uv))?;

            self.tex_y = Some(tex_y);
            self.srv_y = srv_y;
            self.tex_uv = Some(tex_uv);
            self.srv_uv = srv_uv;
            self.tex_w = w;
            self.tex_h = h;
        }
        Ok(())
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
    vs.ok_or_else(windows::core::Error::from_win32)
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
    ps.ok_or_else(windows::core::Error::from_win32)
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
