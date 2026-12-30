//! # Direct3D 11 Egui Painter
//!
//! Высокопроизводительный D3D11-бэкенд для библиотеки egui, использующий
//! аппаратное альфа-смешивание (Premultiplied Alpha), аппаратные Scissor Rects
//! с учетом DPI-масштабирования и динамические буферы вершин/индексов.

use std::collections::HashMap;
use windows::core::s;
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_INDEX_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BOX,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT,
    D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE_ADDRESS_MIRROR, D3D11_TEXTURE_ADDRESS_WRAP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};

const EGUI_VS_HLSL: &str = r#"
cbuffer ScreenConstants : register(b0) {
    float2 u_screen_size;
    float2 u_padding;
};

struct VSInput {
    float2 pos : POSITION;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};

struct PSInput {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};

PSInput main(VSInput input) {
    PSInput output;
    output.pos = float4(
        (input.pos.x / u_screen_size.x) * 2.0 - 1.0,
        1.0 - (input.pos.y / u_screen_size.y) * 2.0,
        0.0,
        1.0
    );
    output.uv  = input.uv;
    output.col = input.col;
    return output;
}
"#;

const EGUI_PS_HLSL: &str = r#"
Texture2D    font_texture : register(t0);
SamplerState font_sampler : register(s0);

struct PSInput {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};

float4 main(PSInput input) : SV_TARGET {
    return input.col * font_texture.Sample(font_sampler, input.uv);
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SamplerKey {
    filter: egui::TextureFilter,
    wrap: egui::TextureWrapMode,
}

impl SamplerKey {
    fn from_options(options: egui::TextureOptions) -> Self {
        Self {
            filter: options.magnification,
            wrap: options.wrap_mode,
        }
    }
}

type TextureEntry = (ID3D11Texture2D, ID3D11ShaderResourceView, SamplerKey);

pub struct D3D11EguiPainter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    constant_buffer: ID3D11Buffer,
    vertex_buffer: ID3D11Buffer,
    index_buffer: ID3D11Buffer,
    vb_capacity: usize,
    ib_capacity: usize,
    blend_state: ID3D11BlendState,
    rasterizer_state: ID3D11RasterizerState,
    sampler_state: ID3D11SamplerState,
    samplers: HashMap<SamplerKey, ID3D11SamplerState>,
    textures: HashMap<egui::TextureId, TextureEntry>,
}

impl D3D11EguiPainter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, windows::core::Error> {
        let (vs, vs_code) = compile_vertex_shader_with_code(device, EGUI_VS_HLSL)?;
        let ps = compile_pixel_shader(device, EGUI_PS_HLSL)?;

        // 1. Создание Input Layout для egui::epaint::Vertex
        let input_elements = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];

        let mut input_layout = None;
        // SAFETY: `input_elements` matches `egui::epaint::Vertex` and `vs_code` is validated by `shader_bytes`.
        unsafe {
            device.CreateInputLayout(
                &input_elements,
                shader_bytes(&vs_code)?,
                Some(&mut input_layout),
            )?;
        }
        let input_layout = input_layout.ok_or(E_POINTER)?;

        // 2. Constant Buffer для передачи разрешения экрана (16 байт)
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut constant_buffer = None;
        // SAFETY: `cb_desc` describes a valid 16-byte dynamic constant buffer.
        unsafe {
            device.CreateBuffer(&cb_desc, None, Some(&mut constant_buffer))?;
        }
        let constant_buffer = constant_buffer.ok_or(E_POINTER)?;

        // 3. Начальные динамические буферы вершин и индексов
        let initial_vb_capacity = 16384;
        let initial_ib_capacity = 32768;

        let vertex_buffer = create_dynamic_buffer(
            device,
            D3D11_BIND_VERTEX_BUFFER.0 as u32,
            initial_vb_capacity * std::mem::size_of::<egui::epaint::Vertex>(),
        )?;
        let index_buffer = create_dynamic_buffer(
            device,
            D3D11_BIND_INDEX_BUFFER.0 as u32,
            initial_ib_capacity * std::mem::size_of::<u32>(),
        )?;

        // 4. Blend State (Premultiplied Alpha)
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: windows::Win32::Foundation::BOOL(1),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_state = None;
        // SAFETY: `blend_desc` contains valid premultiplied-alpha blend constants.
        unsafe {
            device.CreateBlendState(&blend_desc, Some(&mut blend_state))?;
        }
        let blend_state = blend_state.ok_or(E_POINTER)?;

        // 5. Rasterizer State со включенным Scissor Enable и без отсечения граней (Cull None)
        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: windows::Win32::Foundation::BOOL(0),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: windows::Win32::Foundation::BOOL(1),
            ScissorEnable: windows::Win32::Foundation::BOOL(1),
            MultisampleEnable: windows::Win32::Foundation::BOOL(0),
            AntialiasedLineEnable: windows::Win32::Foundation::BOOL(0),
        };
        let mut rasterizer_state = None;
        // SAFETY: `raster_desc` is fully initialized with valid D3D11 rasterizer flags.
        unsafe {
            device.CreateRasterizerState(&raster_desc, Some(&mut rasterizer_state))?;
        }
        let rasterizer_state = rasterizer_state.ok_or(E_POINTER)?;

        // 6. Sampler State для шрифтов (Linear + Clamp)
        let default_key = SamplerKey {
            filter: egui::TextureFilter::Linear,
            wrap: egui::TextureWrapMode::ClampToEdge,
        };
        let sampler_state = create_sampler_state(device, default_key)?;
        let mut samplers = HashMap::new();
        samplers.insert(default_key, sampler_state.clone());

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vs,
            ps,
            input_layout,
            constant_buffer,
            vertex_buffer,
            index_buffer,
            vb_capacity: initial_vb_capacity,
            ib_capacity: initial_ib_capacity,
            blend_state,
            rasterizer_state,
            sampler_state,
            samplers,
            textures: HashMap::new(),
        })
    }

    /// Очистить буфер кадра заданным цветом
    pub fn clear(&self, render_target: &ID3D11RenderTargetView, color_rgba: [f32; 4]) {
        // SAFETY: `render_target` is a valid RTV owned by the caller on this device.
        unsafe {
            self.context
                .ClearRenderTargetView(render_target, &color_rgba);
        }
    }

    /// Обновить текстуры egui (шрифтовой атлас и пользовательские изображения)
    pub fn update_textures(
        &mut self,
        textures_delta: &egui::TexturesDelta,
    ) -> Result<(), windows::core::Error> {
        let mut result = Ok(());
        for (id, delta) in &textures_delta.set {
            if let Err(error) = self.set_texture(*id, delta) {
                self.textures.remove(id);
                result = Err(error);
            }
        }
        result
    }

    pub fn free_textures(&mut self, ids: &[egui::TextureId]) {
        for id in ids {
            self.textures.remove(id);
        }
    }

    fn set_texture(
        &mut self,
        id: egui::TextureId,
        delta: &egui::epaint::ImageDelta,
    ) -> Result<(), windows::core::Error> {
        let (width, height, rgba_data): (usize, usize, std::borrow::Cow<[u8]>) = match &delta.image
        {
            egui::ImageData::Color(image) => {
                let bytes: &[u8] = bytemuck::cast_slice(&image.pixels);
                (
                    image.size[0],
                    image.size[1],
                    std::borrow::Cow::Borrowed(bytes),
                )
            }
            egui::ImageData::Font(font) => {
                // Preserve glyph coverage on dark surfaces; egui defaults to a 0.55 exponent that strengthens thin edges.
                let pixels: Vec<u8> = font
                    .srgba_pixels(Some(1.0))
                    .flat_map(|c| c.to_array())
                    .collect();
                (font.size[0], font.size[1], std::borrow::Cow::Owned(pixels))
            }
        };

        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || rgba_data.len() != width * height * 4
        {
            return Err(E_INVALIDARG.into());
        }
        let sampler_key = SamplerKey::from_options(delta.options);
        if !self.samplers.contains_key(&sampler_key) {
            let sampler = create_sampler_state(&self.device, sampler_key)?;
            self.samplers.insert(sampler_key, sampler);
        }
        if let Some([origin_x, origin_y]) = delta.pos {
            // Частичное обновление уже существующей текстуры
            if let Some((tex, _, existing_key)) = self.textures.get_mut(&id) {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: tex is retained in the texture map for the entire update.
                unsafe { tex.GetDesc(&mut desc) };
                if !fits_texture(
                    [origin_x, origin_y],
                    [width, height],
                    [desc.Width, desc.Height],
                ) {
                    return Err(E_INVALIDARG.into());
                }
                let sub_box = D3D11_BOX {
                    left: origin_x as u32,
                    top: origin_y as u32,
                    front: 0,
                    right: (origin_x + width) as u32,
                    bottom: (origin_y + height) as u32,
                    back: 1,
                };
                // SAFETY: `rgba_data` holds `width * height * 4` bytes and `sub_box` was bounds-checked.
                unsafe {
                    self.context.UpdateSubresource(
                        &*tex,
                        0,
                        Some(&sub_box),
                        rgba_data.as_ptr() as *const _,
                        (width * 4) as u32,
                        0,
                    );
                }
                *existing_key = sampler_key;
            } else {
                return Err(E_INVALIDARG.into());
            }
        } else {
            // Полное создание новой текстуры
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width as u32,
                Height: height as u32,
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
                pSysMem: rgba_data.as_ptr() as *const _,
                SysMemPitch: (width * 4) as u32,
                SysMemSlicePitch: 0,
            };

            let mut tex = None;
            // SAFETY: `init_data` covers `width * height * 4` bytes matching `desc`.
            unsafe {
                self.device
                    .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex))?;
            }
            let tex = tex.ok_or(E_POINTER)?;

            let mut srv = None;
            // SAFETY: `tex` is a live RGBA8 shader-resource texture created on `self.device`.
            unsafe {
                self.device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            }
            let srv = srv.ok_or(E_POINTER)?;

            self.textures.insert(id, (tex, srv, sampler_key));
        }

        Ok(())
    }

    /// Отрисовка сгенерированных egui примитивов
    pub fn paint(
        &mut self,
        render_target: &ID3D11RenderTargetView,
        screen_width: u32,
        screen_height: u32,
        pixels_per_point: f32,
        clipped_primitives: &[egui::ClippedPrimitive],
    ) -> Result<(), windows::core::Error> {
        if screen_width == 0 || screen_height == 0 || clipped_primitives.is_empty() {
            return Ok(());
        }
        if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
            return Err(E_INVALIDARG.into());
        }

        // Подсчет требуемого размера буферов
        let (total_vertices, total_indices) = count_drawable_mesh_elements(clipped_primitives);

        if total_vertices == 0 || total_indices == 0 {
            return Ok(());
        }
        if i32::try_from(total_vertices).is_err() || u32::try_from(total_indices).is_err() {
            return Err(E_OUTOFMEMORY.into());
        }

        // Автоматическое расширение буферов при необходимости.
        // Обновляем буфер и capacity только ПОСЛЕ успешного создания GPU-буфера,
        // чтобы при ошибке CreateBuffer capacity не рассинхронизировалась с реальным размером.
        if total_vertices > self.vb_capacity {
            let new_vb_capacity = total_vertices
                .checked_mul(2)
                .unwrap_or(total_vertices)
                .max(16384);
            let byte_size = new_vb_capacity
                .checked_mul(std::mem::size_of::<egui::epaint::Vertex>())
                .ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;
            let new_vb =
                create_dynamic_buffer(&self.device, D3D11_BIND_VERTEX_BUFFER.0 as u32, byte_size)?;
            self.vertex_buffer = new_vb;
            self.vb_capacity = new_vb_capacity;
        }

        if total_indices > self.ib_capacity {
            let new_ib_capacity = total_indices
                .checked_mul(2)
                .unwrap_or(total_indices)
                .max(32768);
            let byte_size = new_ib_capacity
                .checked_mul(std::mem::size_of::<u32>())
                .ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;
            let new_ib =
                create_dynamic_buffer(&self.device, D3D11_BIND_INDEX_BUFFER.0 as u32, byte_size)?;
            self.index_buffer = new_ib;
            self.ib_capacity = new_ib_capacity;
        }

        if total_vertices > self.vb_capacity || total_indices > self.ib_capacity {
            return Err(windows::core::Error::from(E_INVALIDARG));
        }

        // 1. Копирование вершин в динамический GPU буфер (RAII Unmap на любом пути выхода)
        {
            let mapped = crate::renderer::Mapping::new(
                &self.context,
                &self.vertex_buffer,
                D3D11_MAP_WRITE_DISCARD,
            )?;
            let mut vb_byte_offset = 0usize;
            let mut vb_written = 0usize;
            for clipped in clipped_primitives {
                if let Some(mesh) = drawable_mesh(clipped) {
                    let count = mesh.vertices.len();
                    if vb_written.saturating_add(count) > self.vb_capacity {
                        return Err(windows::core::Error::from(E_INVALIDARG));
                    }
                    let src_bytes: &[u8] = bytemuck::cast_slice(&mesh.vertices);
                    // SAFETY: `mapped.data` covers `self.vb_capacity * size_of::<Vertex>()` bytes,
                    // and `vb_written + count <= self.vb_capacity`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src_bytes.as_ptr(),
                            mapped.data.as_ptr().add(vb_byte_offset),
                            src_bytes.len(),
                        );
                    }
                    vb_byte_offset += src_bytes.len();
                    vb_written += count;
                }
            }
        }

        // 2. Копирование индексов в динамический GPU буфер (RAII Unmap на любом пути выхода)
        {
            let mapped = crate::renderer::Mapping::new(
                &self.context,
                &self.index_buffer,
                D3D11_MAP_WRITE_DISCARD,
            )?;
            let mut ib_byte_offset = 0usize;
            let mut ib_written = 0usize;
            for clipped in clipped_primitives {
                if let Some(mesh) = drawable_mesh(clipped) {
                    let count = mesh.indices.len();
                    if ib_written.saturating_add(count) > self.ib_capacity {
                        return Err(windows::core::Error::from(E_INVALIDARG));
                    }
                    let src_bytes: &[u8] = bytemuck::cast_slice(&mesh.indices);
                    // SAFETY: `mapped.data` covers `self.ib_capacity * size_of::<u32>()` bytes,
                    // and `ib_written + count <= self.ib_capacity`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src_bytes.as_ptr(),
                            mapped.data.as_ptr().add(ib_byte_offset),
                            src_bytes.len(),
                        );
                    }
                    ib_byte_offset += src_bytes.len();
                    ib_written += count;
                }
            }
        }

        // 3. Обновление Constant Buffer (размер экрана)
        {
            let mapped = crate::renderer::Mapping::new(
                &self.context,
                &self.constant_buffer,
                D3D11_MAP_WRITE_DISCARD,
            )?;
            let screen_size_data = [
                screen_width as f32 / pixels_per_point,
                screen_height as f32 / pixels_per_point,
                0.0f32,
                0.0f32,
            ];
            let src_bytes: &[u8] = bytemuck::cast_slice(&screen_size_data);
            // SAFETY: `constant_buffer` is 16 bytes, matching `screen_size_data`.
            unsafe {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), mapped.data.as_ptr(), 16);
            }
        }

        // 4. Настройка конвейера отрисовки Direct3D 11 и последующий сброс привязок
        // SAFETY: All bound D3D11 resources belong to `self.device` and match checked draw counts.
        unsafe {
            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: screen_width as f32,
                Height: screen_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(&[Some(render_target.clone())]), None);

            let blend_factors = [0.0f32, 0.0, 0.0, 0.0];
            self.context
                .OMSetBlendState(Some(&self.blend_state), Some(&blend_factors), 0xFFFFFFFF);
            self.context.RSSetState(Some(&self.rasterizer_state));

            self.context.IASetInputLayout(Some(&self.input_layout));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            let stride = std::mem::size_of::<egui::epaint::Vertex>() as u32;
            let offset = 0u32;
            self.context.IASetVertexBuffers(
                0,
                1,
                Some(&Some(self.vertex_buffer.clone())),
                Some(&stride),
                Some(&offset),
            );
            self.context
                .IASetIndexBuffer(Some(&self.index_buffer), DXGI_FORMAT_R32_UINT, 0);

            self.context.VSSetShader(Some(&self.vs), None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.constant_buffer.clone())]));

            self.context.PSSetShader(Some(&self.ps), None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler_state.clone())]));

            // 5. Поэлементная отрисовка сеток с учетом Scissor Rects
            let mut vertex_offset = 0i32;
            let mut index_offset = 0u32;

            for clipped in clipped_primitives {
                if let Some(mesh) = drawable_mesh(clipped) {
                    if let Some(scissor) = clip_rect_to_scissor(
                        clipped.clip_rect,
                        pixels_per_point,
                        screen_width,
                        screen_height,
                    ) {
                        self.context.RSSetScissorRects(Some(&[scissor]));

                        if let Some((_, srv, sampler_key)) = self.textures.get(&mesh.texture_id) {
                            let sampler = self
                                .samplers
                                .get(sampler_key)
                                .unwrap_or(&self.sampler_state);
                            self.context
                                .PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                            self.context
                                .PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                            self.context.DrawIndexed(
                                mesh.indices.len() as u32,
                                index_offset,
                                vertex_offset,
                            );
                        }
                    }

                    vertex_offset += mesh.vertices.len() as i32;
                    index_offset += mesh.indices.len() as u32;
                }
            }

            // Сброс привязок конвейера, чтобы не оставлять висячие ссылки в immediate context.
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            let null_samplers: [Option<ID3D11SamplerState>; 1] = [None];
            self.context.PSSetSamplers(0, Some(&null_samplers));
            let null_cb: [Option<ID3D11Buffer>; 1] = [None];
            self.context.VSSetConstantBuffers(0, Some(&null_cb));
            let null_vb: [Option<ID3D11Buffer>; 1] = [None];
            let zero = 0u32;
            self.context
                .IASetVertexBuffers(0, 1, Some(&null_vb[0]), Some(&zero), Some(&zero));
            self.context.IASetIndexBuffer(None, DXGI_FORMAT_R32_UINT, 0);
            self.context.IASetInputLayout(None);
            self.context.OMSetBlendState(None, None, 0xFFFFFFFF);
            self.context.RSSetState(None);
        }

        Ok(())
    }
}

fn clip_rect_to_scissor(
    clip_rect: egui::Rect,
    pixels_per_point: f32,
    screen_width: u32,
    screen_height: u32,
) -> Option<RECT> {
    if !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
        || !clip_rect.min.x.is_finite()
        || !clip_rect.min.y.is_finite()
        || !clip_rect.max.x.is_finite()
        || !clip_rect.max.y.is_finite()
    {
        return None;
    }
    let min_x = (clip_rect.min.x * pixels_per_point)
        .round()
        .clamp(0.0, screen_width as f32) as i32;
    let min_y = (clip_rect.min.y * pixels_per_point)
        .round()
        .clamp(0.0, screen_height as f32) as i32;
    let max_x = (clip_rect.max.x * pixels_per_point)
        .round()
        .clamp(0.0, screen_width as f32) as i32;
    let max_y = (clip_rect.max.y * pixels_per_point)
        .round()
        .clamp(0.0, screen_height as f32) as i32;
    (max_x > min_x && max_y > min_y).then_some(RECT {
        left: min_x,
        top: min_y,
        right: max_x,
        bottom: max_y,
    })
}

fn create_sampler_state(
    device: &ID3D11Device,
    key: SamplerKey,
) -> Result<ID3D11SamplerState, windows::core::Error> {
    let filter = match key.filter {
        egui::TextureFilter::Nearest => D3D11_FILTER_MIN_MAG_MIP_POINT,
        egui::TextureFilter::Linear => D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    };
    let address = match key.wrap {
        egui::TextureWrapMode::ClampToEdge => D3D11_TEXTURE_ADDRESS_CLAMP,
        egui::TextureWrapMode::Repeat => D3D11_TEXTURE_ADDRESS_WRAP,
        egui::TextureWrapMode::MirroredRepeat => D3D11_TEXTURE_ADDRESS_MIRROR,
    };
    let sampler_desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: address,
        AddressV: address,
        AddressW: address,
        ComparisonFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_NEVER,
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut sampler = None;
    // SAFETY: `sampler_desc` contains valid D3D11 filter and addressing enums.
    unsafe {
        device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;
    }
    sampler.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

/// Единый фильтр рисуемых мешей для подсчета размера, загрузки буферов и отрисовки:
/// меши с пустыми вершинами или пустыми индексами пропускаются синхронно во всех проходах.
#[inline]
fn drawable_mesh(clipped: &egui::ClippedPrimitive) -> Option<&egui::epaint::Mesh> {
    if let egui::epaint::Primitive::Mesh(ref mesh) = clipped.primitive {
        if !mesh.vertices.is_empty() && !mesh.indices.is_empty() {
            return Some(mesh);
        }
    }
    None
}

#[inline]
fn count_drawable_mesh_elements(clipped_primitives: &[egui::ClippedPrimitive]) -> (usize, usize) {
    let mut total_vertices = 0usize;
    let mut total_indices = 0usize;
    for clipped in clipped_primitives {
        if let Some(mesh) = drawable_mesh(clipped) {
            total_vertices += mesh.vertices.len();
            total_indices += mesh.indices.len();
        }
    }
    (total_vertices, total_indices)
}

fn create_dynamic_buffer(
    device: &ID3D11Device,
    bind_flags: u32,
    size_bytes: usize,
) -> Result<ID3D11Buffer, windows::core::Error> {
    let byte_width =
        u32::try_from(size_bytes).map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: bind_flags,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    // SAFETY: desc валиден и описывает динамический буфер D3D11 размером byte_width.
    unsafe {
        device.CreateBuffer(&desc, None, Some(&mut buffer))?;
    }
    buffer.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

fn fits_texture(origin: [usize; 2], size: [usize; 2], bounds: [u32; 2]) -> bool {
    (0..2).all(|i| {
        origin[i]
            .checked_add(size[i])
            .is_some_and(|end| end <= bounds[i] as usize)
    })
}

#[test]
fn partial_texture_updates_stay_in_bounds() {
    assert!(fits_texture([2, 1], [6, 3], [8, 4]));
    assert!(!fits_texture([2, 2], [6, 3], [8, 4]));
    assert!(!fits_texture([usize::MAX, 1], [6, 3], [8, 4]));
}

#[test]
#[ignore = "requires a D3D11 device"]
fn texture_delta_keeps_drawable_textures_until_free() {
    use egui::{epaint::ImageDelta, Color32, ColorImage, TextureId, TextureOptions};
    let device = crate::decoder::create_video_d3d11_device().unwrap();
    // SAFETY: The device stays alive and only this thread uses the context.
    let context = unsafe { device.GetImmediateContext().unwrap() };
    let mut painter = D3D11EguiPainter::new(&device, &context).unwrap();
    let full = ImageDelta::full(
        ColorImage::new([2, 2], Color32::WHITE),
        TextureOptions::LINEAR,
    );
    let invalid = ImageDelta::partial(
        [1, 0],
        ColorImage::new([2, 2], Color32::BLACK),
        TextureOptions::LINEAR,
    );
    let bad = TextureId::Managed(1);
    let good = TextureId::Managed(2);
    let delta = egui::TexturesDelta {
        set: vec![(bad, full.clone()), (bad, invalid), (good, full)],
        free: vec![good],
    };
    assert_eq!(
        painter.update_textures(&delta).unwrap_err().code(),
        E_INVALIDARG
    );
    assert!(!painter.textures.contains_key(&bad));
    assert!(painter.textures.contains_key(&good));
    painter.free_textures(&delta.free);
    assert!(painter.textures.is_empty());
}

pub(crate) fn shader_bytes(
    blob: &windows::Win32::Graphics::Direct3D::ID3DBlob,
) -> windows::core::Result<&[u8]> {
    // SAFETY: The D3D compiler owns the bytecode for the lifetime of the borrowed blob.
    unsafe {
        let ptr = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 || len > isize::MAX as usize {
            return Err(E_POINTER.into());
        }
        Ok(std::slice::from_raw_parts(ptr, len))
    }
}

pub(crate) fn compile_hlsl_shader(
    source: &str,
    target: windows::core::PCSTR,
    label: &str,
) -> Result<windows::Win32::Graphics::Direct3D::ID3DBlob, windows::core::Error> {
    let mut code = None;
    let mut error = None;
    // SAFETY: D3DCompile читает валидный срез `source` и возвращает скомпилированный байткод или буфер ошибки.
    unsafe {
        let hr = D3DCompile(
            source.as_ptr() as *const _,
            source.len(),
            None,
            None,
            None,
            s!("main"),
            target,
            0,
            0,
            &mut code,
            Some(&mut error),
        );
        if let Err(e) = hr {
            if let Some(msg) = error.as_ref().and_then(|blob| shader_bytes(blob).ok()) {
                tracing::error!("{} compile error: {}", label, String::from_utf8_lossy(msg));
            }
            return Err(e);
        }
        code.ok_or_else(|| windows::core::Error::from(E_POINTER))
    }
}

fn compile_vertex_shader_with_code(
    device: &ID3D11Device,
    source: &str,
) -> Result<
    (
        ID3D11VertexShader,
        windows::Win32::Graphics::Direct3D::ID3DBlob,
    ),
    windows::core::Error,
> {
    let code = compile_hlsl_shader(source, s!("vs_5_0"), "Egui vertex shader")?;
    let mut vs = None;
    // SAFETY: code содержит валидный байткод скомпилированного вершинного шейдера.
    unsafe {
        device.CreateVertexShader(shader_bytes(&code)?, None, Some(&mut vs))?;
    }
    let vs = vs.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
    Ok((vs, code))
}

fn compile_pixel_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<ID3D11PixelShader, windows::core::Error> {
    let code = compile_hlsl_shader(source, s!("ps_5_0"), "Egui pixel shader")?;
    let mut ps = None;
    // SAFETY: code содержит валидный байткод скомпилированного пиксельного шейдера.
    unsafe {
        device.CreatePixelShader(shader_bytes(&code)?, None, Some(&mut ps))?;
    }
    ps.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_vertex(x: f32) -> egui::epaint::Vertex {
        egui::epaint::Vertex {
            pos: egui::pos2(x, 0.0),
            uv: egui::pos2(0.0, 0.0),
            color: egui::Color32::WHITE,
        }
    }

    #[test]
    fn degenerate_meshes_stay_in_lockstep_across_count_upload_and_draw() {
        let clip_rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 100.0));

        // 1. Вершины есть, индексов нет (должен пропускаться во всех трех проходах)
        let mut mesh_no_indices = egui::epaint::Mesh::default();
        mesh_no_indices
            .vertices
            .extend([dummy_vertex(1.0), dummy_vertex(2.0), dummy_vertex(3.0)]);

        // 2. Индексы есть, вершин нет (должен пропускаться во всех трех проходах)
        let mut mesh_no_vertices = egui::epaint::Mesh::default();
        mesh_no_vertices.indices.extend([0, 1, 2]);

        // 3. Валидный треугольник #1
        let mut mesh_a = egui::epaint::Mesh::default();
        mesh_a
            .vertices
            .extend([dummy_vertex(10.0), dummy_vertex(11.0), dummy_vertex(12.0)]);
        mesh_a.indices.extend([0, 1, 2]);

        // 4. Валидный квадрат #2
        let mut mesh_b = egui::epaint::Mesh::default();
        mesh_b.vertices.extend([
            dummy_vertex(20.0),
            dummy_vertex(21.0),
            dummy_vertex(22.0),
            dummy_vertex(23.0),
        ]);
        mesh_b.indices.extend([0, 1, 2, 0, 2, 3]);

        let primitives = vec![
            egui::ClippedPrimitive {
                clip_rect,
                primitive: egui::epaint::Primitive::Mesh(mesh_no_indices),
            },
            egui::ClippedPrimitive {
                clip_rect,
                primitive: egui::epaint::Primitive::Mesh(mesh_no_vertices),
            },
            egui::ClippedPrimitive {
                clip_rect,
                primitive: egui::epaint::Primitive::Mesh(mesh_a),
            },
            egui::ClippedPrimitive {
                clip_rect,
                primitive: egui::epaint::Primitive::Mesh(mesh_b),
            },
        ];

        let (total_v, total_i) = count_drawable_mesh_elements(&primitives);
        assert_eq!(total_v, 7);
        assert_eq!(total_i, 9);

        let mut vb_written = 0usize;
        let mut ib_written = 0usize;
        let mut draw_offsets = Vec::new();
        for clipped in &primitives {
            if let Some(mesh) = drawable_mesh(clipped) {
                draw_offsets.push((
                    vb_written,
                    ib_written,
                    mesh.vertices.len(),
                    mesh.indices.len(),
                ));
                vb_written += mesh.vertices.len();
                ib_written += mesh.indices.len();
            }
        }
        assert_eq!(vb_written, total_v);
        assert_eq!(ib_written, total_i);
        assert_eq!(draw_offsets, vec![(0, 0, 3, 3), (3, 3, 4, 6)]);
    }

    #[test]
    fn clip_rect_to_scissor_rejects_non_finite_and_clamps() {
        let valid = egui::Rect::from_min_max(egui::pos2(-10.0, 2.5), egui::pos2(100.0, 200.0));
        let scissor = clip_rect_to_scissor(valid, 1.5, 120, 200).unwrap();
        assert_eq!(scissor.left, 0);
        assert_eq!(scissor.top, 4);
        assert_eq!(scissor.right, 120);
        assert_eq!(scissor.bottom, 200);

        let nan_rect = egui::Rect::from_min_max(egui::pos2(f32::NAN, 0.0), egui::pos2(10.0, 10.0));
        assert!(clip_rect_to_scissor(nan_rect, 1.0, 100, 100).is_none());
        let inf_rect =
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(f32::INFINITY, 10.0));
        assert!(clip_rect_to_scissor(inf_rect, 1.0, 100, 100).is_none());
        assert!(clip_rect_to_scissor(valid, f32::NAN, 100, 100).is_none());
        assert!(clip_rect_to_scissor(valid, 0.0, 100, 100).is_none());
    }
}
