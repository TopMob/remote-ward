use crate::EncodeError;
use windows::core::s;
use windows::Win32::Graphics::{Direct3D::Fxc::D3DCompile, Direct3D11::*, Dxgi::Common::*};

type Slot = (ID3D11Texture2D, ID3D11CommandList);

pub(super) struct Compute {
    context: ID3D11DeviceContext,
    input: ID3D11Texture2D,
    primary: Slot,
    extra: Option<Slot>,
    dst: (u32, u32),
    shaders: [ID3D11ComputeShader; 2],
}

fn shader(device: &ID3D11Device, source: &str) -> Result<ID3D11ComputeShader, EncodeError> {
    let mut blob = None;
    let mut shader = None;
    // SAFETY: Source and compiled bytes remain live for both synchronous calls.
    unsafe {
        D3DCompile(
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
            None,
        )?;
        let blob = blob.ok_or(EncodeError::DeviceLost)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize());
        device.CreateComputeShader(bytes, None, Some(&mut shader))?;
    }
    shader.ok_or(EncodeError::DeviceLost)
}

fn record(
    device: &ID3D11Device,
    input: &ID3D11Texture2D,
    dst: (u32, u32),
    shaders: &[ID3D11ComputeShader; 2],
) -> Result<Slot, EncodeError> {
    let output = super::texture(device, dst, DXGI_FORMAT_NV12, D3D11_BIND_UNORDERED_ACCESS)?;
    let mut list = None;
    // SAFETY: The recorded list retains its bindings. Separate dispatches avoid
    // simultaneous writable views of different planes of the same resource.
    unsafe {
        let mut deferred = None;
        device.CreateDeferredContext(0, Some(&mut deferred))?;
        let deferred = deferred.ok_or(EncodeError::DeviceLost)?;
        let mut srv = None;
        device.CreateShaderResourceView(input, None, Some(&mut srv))?;
        let mut sampler = None;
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
        deferred.CSSetShaderResources(0, Some(&[Some(srv.ok_or(EncodeError::DeviceLost)?)]));
        deferred.CSSetSamplers(0, Some(&[Some(sampler.ok_or(EncodeError::DeviceLost)?)]));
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
            let view = Some(view.ok_or(EncodeError::DeviceLost)?);
            deferred.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
            deferred.CSSetShader(&shaders[i], None);
            deferred.Dispatch((dst.0 >> i).div_ceil(8), (dst.1 >> i).div_ceil(8), 1);
        }
        deferred.FinishCommandList(false, Some(&mut list))?;
    }
    Ok((output, list.ok_or(EncodeError::DeviceLost)?))
}

impl Compute {
    pub(super) fn new(
        device: &ID3D11Device,
        src: (u32, u32),
        dst: (u32, u32),
    ) -> Result<Self, EncodeError> {
        // Capture surfaces need not support SRVs. One GPU-local copy also keeps
        // capture resources out of the replayable command lists.
        let input = super::texture(
            device,
            src,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_SHADER_RESOURCE,
        )?;
        let shaders = [
            shader(device, include_str!("scale.hlsl"))?,
            shader(
                device,
                concat!("#define CHROMA 1\n", include_str!("scale.hlsl")),
            )?,
        ];
        let primary = record(device, &input, dst, &shaders)?;
        // SAFETY: Caller enables multithread protection before creating the converter.
        let context = unsafe { device.GetImmediateContext()? };
        Ok(Self {
            context,
            input,
            primary,
            extra: None,
            dst,
            shaders,
        })
    }

    pub(super) fn output(&self) -> &ID3D11Texture2D {
        &self.primary.0
    }

    pub(super) fn worker_slots(
        &mut self,
        device: &ID3D11Device,
    ) -> Result<[ID3D11Texture2D; 2], EncodeError> {
        let slot = record(device, &self.input, self.dst, &self.shaders)?;
        let slots = [self.primary.0.clone(), slot.0.clone()];
        self.extra = Some(slot);
        Ok(slots)
    }

    pub(super) fn convert_into(
        &self,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
    ) -> Result<(), EncodeError> {
        let (_, commands) = std::iter::once(&self.primary)
            .chain(&self.extra)
            .find(|(t, _)| t == output)
            .ok_or(EncodeError::DeviceLost)?;
        // SAFETY: Capture and conversion use the same device and ordered context.
        // Restore the caller's bindings after replay.
        unsafe {
            self.context.CopyResource(&self.input, input);
            self.context.ExecuteCommandList(commands, true);
        }
        Ok(())
    }

    pub(super) fn flush(&self) {
        // SAFETY: `self.context` is the protected D3D11 immediate context for this device.
        unsafe {
            self.context.Flush();
        }
    }
}
