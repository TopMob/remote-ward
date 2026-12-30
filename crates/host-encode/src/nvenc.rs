use core_protocol::VideoCodec;
use libloading::os::windows::{Library as WindowsLibrary, LOAD_LIBRARY_SEARCH_SYSTEM32};
use libloading::Library;
use moq_nvenc::sys::nvEncodeAPI::*;
use std::ffi::c_void;
use std::ptr;
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Multithread, ID3D11Texture2D, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

const NVIDIA_VENDOR_ID: u32 = 0x10DE;
const MAX_BITRATE_KBPS: u32 = u32::MAX / 1000;

/// GUID для пресета P1 (ultra-low latency / fastest) кодировщика NVIDIA NVENC
pub const NV_ENC_PRESET_P1_GUID: GUID = GUID {
    Data1: 0xfc0a_8d3e,
    Data2: 0x45f8,
    Data3: 0x4cf8,
    Data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};

/// GUID для пресета P2 кодировщика NVIDIA NVENC
pub const NV_ENC_PRESET_P2_GUID: GUID = GUID {
    Data1: 0xf581_cfb8,
    Data2: 0x88d6,
    Data3: 0x4381,
    Data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};

/// GUID для пресета P3 кодировщика NVIDIA NVENC
pub const NV_ENC_PRESET_P3_GUID: GUID = GUID {
    Data1: 0x3685_0110,
    Data2: 0x3a07,
    Data3: 0x441f,
    Data4: [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
};

/// GUID для пресета P4 (balanced) кодировщика NVIDIA NVENC
pub const NV_ENC_PRESET_P4_GUID: GUID = GUID {
    Data1: 0x90a7_b826,
    Data2: 0xdf06,
    Data3: 0x4862,
    Data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};

/// GUID для устаревшего пресета LOW_LATENCY_HP (NVIDIA SDK <= 9)
pub const NV_ENC_PRESET_LOW_LATENCY_HP_GUID: GUID = GUID {
    Data1: 0x6708_2a44,
    Data2: 0x4bad,
    Data3: 0x48fa,
    Data4: [0x98, 0xea, 0x93, 0x05, 0x6d, 0x15, 0x0a, 0x58],
};

/// GUID для устаревшего пресета DEFAULT (NVIDIA SDK <= 9)
pub const NV_ENC_PRESET_DEFAULT_GUID: GUID = GUID {
    Data1: 0xb2df_b705,
    Data2: 0x4ebd,
    Data3: 0x4c49,
    Data4: [0x9b, 0x5f, 0x24, 0xa7, 0x77, 0xd3, 0xe5, 0x87],
};

use crate::error::EncodeError;

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub latency_us: u64,
}

struct RegisteredTexture {
    handle: NV_ENC_REGISTERED_PTR,
    /// Удерживает COM-ссылку (AddRef) на ID3D11Texture2D, пока ресурс зарегистрирован в NVENC,
    /// исключая освобождение текстуры и ABA-алиасинг адреса в кэше.
    _texture_ref: ID3D11Texture2D,
}

/// Only mark a stream entry point when the first coded slice is IDR and
/// its in-band parameter sets precede it. NVENC produces Annex B units.
pub(crate) fn has_refresh_headers(codec: VideoCodec, data: &[u8]) -> bool {
    let mut headers = 0;
    for (i, prefix) in data.windows(3).enumerate() {
        if prefix != [0, 0, 1] {
            continue;
        }
        let Some(&byte) = data.get(i + 3) else {
            return false;
        };
        if byte & 0x80 != 0 {
            return false;
        }
        match codec {
            VideoCodec::H264 => match byte & 31 {
                7 => headers |= 1,
                8 => headers |= 2,
                5 => return headers == 3 && data.len() > i + 4,
                1..=4 => return false,
                _ => {}
            },
            VideoCodec::HEVC => match (byte >> 1) & 63 {
                32 => headers |= 1,
                33 => headers |= 2,
                34 => headers |= 4,
                19 | 20 => return headers == 7 && data.len() > i + 5,
                0..=31 => return false,
                _ => {}
            },
        }
    }
    false
}

pub struct NvencEncoder {
    fn_list: NV_ENCODE_API_FUNCTION_LIST,
    encoder_ptr: *mut c_void,
    device_ptr: *mut c_void,
    input_format: NV_ENC_BUFFER_FORMAT,
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodec,
    encode_guid: GUID,
    preset_guid: GUID,
    selected_tuning: NV_ENC_TUNING_INFO,
    output_bitstream: NV_ENC_OUTPUT_PTR,
    frame_count: u64,
    encode_config: NV_ENC_CONFIG,
    registered_resources: std::collections::HashMap<usize, RegisteredTexture>,
    /// Удерживает COM-ссылку (AddRef) на ID3D11Device до завершения nvEncDestroyEncoder в Drop.
    _device_ref: Option<ID3D11Device>,
    _lib: Library,
}

// SAFETY: NvencEncoder owns exclusive access to the NVENC session and requires `&mut self`
// for encode and reconfigure operations. Construction verifies `ID3D11Multithread` protection
// on the D3D11 immediate context, and COM references (`ID3D11Device` / `ID3D11Texture2D`)
// are safe to transfer across threads.
unsafe impl Send for NvencEncoder {}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        // 1. Unregister all cached resources while COM texture and device references are alive.
        self.clear_registered_resources();
        // SAFETY: Output bitstream and encoder session are destroyed in reverse order only when
        // `encoder_ptr` is non-null; `_device_ref` and `_lib` remain alive until `Drop` finishes.
        unsafe {
            if !self.encoder_ptr.is_null() {
                if !self.output_bitstream.is_null() {
                    if let Some(destroy_bitstream) = self.fn_list.nvEncDestroyBitstreamBuffer {
                        let _ = destroy_bitstream(self.encoder_ptr, self.output_bitstream);
                    }
                    self.output_bitstream = ptr::null_mut();
                }
                if let Some(destroy_encoder) = self.fn_list.nvEncDestroyEncoder {
                    let _ = destroy_encoder(self.encoder_ptr);
                }
                self.encoder_ptr = ptr::null_mut();
            }
        }
    }
}

fn is_device_lost_status(status: NVENCSTATUS) -> bool {
    matches!(
        status,
        NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST
            | NVENCSTATUS::NV_ENC_ERR_INVALID_DEVICE
            | NVENCSTATUS::NV_ENC_ERR_INVALID_ENCODERDEVICE
    )
}

fn classify_nvenc_error(
    status: NVENCSTATUS,
    fallback: impl FnOnce() -> EncodeError,
) -> EncodeError {
    if is_device_lost_status(status) {
        EncodeError::DeviceLost
    } else {
        fallback()
    }
}

fn validate_bitrate_kbps(bitrate_kbps: u32) -> Result<(), EncodeError> {
    if !(1..=MAX_BITRATE_KBPS).contains(&bitrate_kbps) {
        return Err(EncodeError::Unsupported("NVENC bitrate out of range"));
    }
    Ok(())
}

fn validate_dimensions(
    width: u32,
    height: u32,
    format: crate::InputFormat,
) -> Result<(), EncodeError> {
    if width == 0 || height == 0 {
        return Err(EncodeError::Unsupported(
            "NVENC dimensions must be positive",
        ));
    }
    if format == crate::InputFormat::Nv12 && (!width.is_multiple_of(2) || !height.is_multiple_of(2))
    {
        return Err(EncodeError::Unsupported(
            "NVENC NV12 dimensions must be even",
        ));
    }
    Ok(())
}

fn ensure_nvidia_adapter(device: &ID3D11Device) -> Result<(), EncodeError> {
    // SAFETY: `device` is a live COM `ID3D11Device` reference.
    if let Err(err) = unsafe { device.GetDeviceRemovedReason() } {
        tracing::debug!(%err, "D3D11 device already removed before NVENC initialization");
        return Err(EncodeError::DeviceLost);
    }
    if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
        // SAFETY: `dxgi` is a live COM `IDXGIDevice` queried from `device`.
        let desc = unsafe { dxgi.GetAdapter().and_then(|adapter| adapter.GetDesc()) }?;
        if desc.VendorId != NVIDIA_VENDOR_ID {
            return Err(EncodeError::Unsupported("non-NVIDIA D3D11 adapter"));
        }
    }
    Ok(())
}

fn ensure_multithread_protected(device: &ID3D11Device) -> Result<(), EncodeError> {
    // SAFETY: `device` is a live COM `ID3D11Device` reference.
    let immediate = unsafe { device.GetImmediateContext()? };
    let protection = immediate.cast::<ID3D11Multithread>()?;
    // SAFETY: `protection` is a live COM `ID3D11Multithread` interface on the immediate context.
    if !unsafe { protection.GetMultithreadProtected() }.as_bool() {
        return Err(EncodeError::Unsupported("unprotected D3D11 context"));
    }
    Ok(())
}

/// Применяет строгий CBR rate control с 1-кадровым VBV-буфером без maxQP-всплесков.
fn apply_cbr_rc_params(rc: &mut NV_ENC_RC_PARAMS, bitrate_kbps: u32, fps: u32) {
    let effective_fps = fps.max(1);
    let avg_bitrate = bitrate_kbps.saturating_mul(1000);
    let vbv_size = (avg_bitrate / effective_fps).max(1);

    rc.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
    rc.averageBitRate = avg_bitrate;
    rc.maxBitRate = avg_bitrate;
    rc.vbvBufferSize = vbv_size;
    rc.vbvInitialDelay = vbv_size;
    rc.set_zeroReorderDelay(1);
    rc.set_strictGOPTarget(0);
    rc.lowDelayKeyFrameScale = 1;
    // Отключаем maxQP, чтобы при резкой смене сцены кодировщик не нарушал бюджет VBV/CBR.
    rc.set_enableMaxQP(0);
}

fn apply_low_latency_rc_params(rc: &mut NV_ENC_RC_PARAMS, bitrate_kbps: u32, fps: u32) {
    apply_cbr_rc_params(rc, bitrate_kbps, fps);
    // Keep ultra-low-latency encoding single-pass with no lookahead or temporal AQ delay.
    rc.multiPass = NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
    rc.set_enableAQ(1);
    rc.set_aqStrength(1);
    rc.set_enableTemporalAQ(0);
    rc.set_enableLookahead(0);
    rc.lookaheadDepth = 0;
    rc.minQP = NV_ENC_QP {
        qpInterP: 10,
        qpInterB: 10,
        qpIntra: 10,
    };
    rc.set_enableMinQP(1);
}

/// Запрос аппаратной возможности NVENC через `nvEncGetEncodeCaps`.
fn query_encode_cap(
    fn_list: &NV_ENCODE_API_FUNCTION_LIST,
    encoder_ptr: *mut c_void,
    encode_guid: GUID,
    cap: NV_ENC_CAPS,
) -> i32 {
    let Some(get_caps) = fn_list.nvEncGetEncodeCaps else {
        return 0;
    };
    let mut caps_param = NV_ENC_CAPS_PARAM {
        version: NV_ENC_CAPS_PARAM_VER,
        capsToQuery: cap,
        ..Default::default()
    };
    let mut val: i32 = 0;
    // SAFETY: `encoder_ptr` — активная сессия NVENC, `caps_param` инициализирован версией `NV_ENC_CAPS_PARAM_VER`.
    let status = unsafe { get_caps(encoder_ptr, encode_guid, &mut caps_param, &mut val) };
    if status == NVENCSTATUS::NV_ENC_SUCCESS {
        val
    } else {
        0
    }
}

pub struct NvencFactory;

impl crate::EncoderFactory for NvencFactory {
    fn open(
        &self,
        device: &ID3D11Device,
        (w, h): (u32, u32),
        format: crate::InputFormat,
        settings: crate::Settings,
    ) -> Result<Box<dyn crate::Encoder<ID3D11Texture2D>>, EncodeError> {
        ensure_nvidia_adapter(device)?;
        // SAFETY: The typed device stays alive through initialization.
        Ok(Box::new(unsafe {
            NvencEncoder::open_device(
                device.as_raw(),
                w,
                h,
                settings.fps,
                settings.bitrate_kbps,
                settings.codec,
                format,
            )?
        }))
    }
}

impl crate::Encoder<ID3D11Texture2D> for NvencEncoder {
    fn reconfigure(&mut self, settings: crate::Settings) -> Result<(), EncodeError> {
        self.reconfigure(settings.bitrate_kbps, settings.fps)
    }
    fn encode(
        &mut self,
        frame: &ID3D11Texture2D,
        refresh: bool,
        reusable: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        validate_d3d11_texture(
            self.device_ptr,
            self.width,
            self.height,
            self.input_format,
            frame,
        )?;
        // SAFETY: The texture was validated against this encoder's device, dimensions,
        // and format, and stays borrowed until synchronous completion.
        unsafe { self.encode_frame_raw_into_ex(frame.as_raw(), refresh, reusable, bytes) }
    }
}

fn validate_d3d11_texture(
    expected_device_ptr: *mut c_void,
    expected_width: u32,
    expected_height: u32,
    expected_format: NV_ENC_BUFFER_FORMAT,
    texture: &ID3D11Texture2D,
) -> Result<(), EncodeError> {
    if expected_device_ptr.is_null() {
        return Err(EncodeError::DeviceLost);
    }
    // SAFETY: `texture` is a live COM `ID3D11Texture2D` reference.
    let tex_device = unsafe { texture.GetDevice()? };
    if tex_device.as_raw() != expected_device_ptr {
        return Err(EncodeError::DeviceLost);
    }
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` is a valid COM object and `desc` is writable stack memory.
    unsafe {
        texture.GetDesc(&mut desc);
    }
    let expected_dxgi = match expected_format {
        NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB => DXGI_FORMAT_B8G8R8A8_UNORM,
        NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12 => DXGI_FORMAT_NV12,
        _ => {
            return Err(EncodeError::Unsupported(
                "unsupported NVENC D3D11 input format",
            ))
        }
    };
    if desc.Width != expected_width
        || desc.Height != expected_height
        || desc.Format != expected_dxgi
        || desc.SampleDesc.Count != 1
        || desc.MipLevels != 1
        || desc.ArraySize != 1
    {
        return Err(EncodeError::Unsupported(
            "D3D11 texture description does not match encoder configuration",
        ));
    }
    Ok(())
}

fn check_driver_version(version: u32) -> Result<(), EncodeError> {
    // NvEncodeAPIGetMaxSupportedVersion uses major << 4 | minor, unlike the session ABI.
    let required = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
    if version < required {
        return Err(EncodeError::Unsupported("NVENC driver API version"));
    }
    Ok(())
}

fn probe_input(
    api: &NV_ENCODE_API_FUNCTION_LIST,
    session: *mut c_void,
    codec: GUID,
    width: u32,
    height: u32,
    input_format: NV_ENC_BUFFER_FORMAT,
) -> Result<(), EncodeError> {
    let unsupported = EncodeError::Unsupported("NVENC capability API missing");
    let (Some(count_codecs), Some(get_codecs), Some(count_formats), Some(get_formats)) = (
        api.nvEncGetEncodeGUIDCount,
        api.nvEncGetEncodeGUIDs,
        api.nvEncGetInputFormatCount,
        api.nvEncGetInputFormats,
    ) else {
        return Err(unsupported);
    };
    let mut count = 0;
    let mut written = 0;
    // SAFETY: These calls operate on the live, uninitialized encoder session.
    // Allocate each output array to the queried size and validate returned counts.
    unsafe {
        if count_codecs(session, &mut count) != NVENCSTATUS::NV_ENC_SUCCESS
            || !(1..=256).contains(&count)
        {
            return Err(EncodeError::Unsupported("NVENC codec inventory"));
        }
        let mut codecs = vec![GUID::default(); count as usize];
        if get_codecs(session, codecs.as_mut_ptr(), count, &mut written)
            != NVENCSTATUS::NV_ENC_SUCCESS
            || written > count
            || !codecs[..written as usize].iter().any(|g| {
                g.Data1 == codec.Data1
                    && g.Data2 == codec.Data2
                    && g.Data3 == codec.Data3
                    && g.Data4 == codec.Data4
            })
        {
            return Err(EncodeError::Unsupported("NVENC codec GUID"));
        }
        if count_formats(session, codec, &mut count) != NVENCSTATUS::NV_ENC_SUCCESS
            || !(1..=256).contains(&count)
        {
            return Err(EncodeError::Unsupported("NVENC input inventory"));
        }
        let mut formats =
            vec![NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_UNDEFINED; count as usize];
        written = 0;
        if get_formats(session, codec, formats.as_mut_ptr(), count, &mut written)
            != NVENCSTATUS::NV_ENC_SUCCESS
            || written > count
            || !formats[..written as usize].contains(&input_format)
        {
            return Err(EncodeError::Unsupported("NVENC input format"));
        }
    }
    let cap = |c| query_encode_cap(api, session, codec, c).max(0) as u32;
    let max_w = cap(NV_ENC_CAPS::NV_ENC_CAPS_WIDTH_MAX);
    let max_h = cap(NV_ENC_CAPS::NV_ENC_CAPS_HEIGHT_MAX);
    if (max_w > 0 && width > max_w)
        || (max_h > 0 && height > max_h)
        || width < cap(NV_ENC_CAPS::NV_ENC_CAPS_WIDTH_MIN)
        || height < cap(NV_ENC_CAPS::NV_ENC_CAPS_HEIGHT_MIN)
    {
        return Err(EncodeError::Unsupported("NVENC capture dimensions"));
    }
    tracing::debug!(
        max_w,
        max_h,
        async_supported = cap(NV_ENC_CAPS::NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT),
        dynamic_bitrate = cap(NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE),
        "NVENC capabilities"
    );
    Ok(())
}

impl NvencEncoder {
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn device_ptr(&self) -> *mut c_void {
        self.device_ptr
    }

    pub fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: VideoCodec,
    ) -> Result<Self, EncodeError> {
        // SAFETY: `device` — валидная ссылка на COM-интерфейс `ID3D11Device`,
        // поэтому `device.as_raw()` валиден и не равен null на время вызова.
        unsafe {
            Self::new_from_raw_device(device.as_raw(), width, height, fps, bitrate_kbps, codec)
        }
    }

    /// Инициализация энкодера через сырой указатель устройства Direct3D 11.
    ///
    /// # Safety
    ///
    /// Если `device_ptr` не равен null, он обязан указывать на живой COM-объект
    /// `ID3D11Device`, валидный как минимум на время этого вызова.
    pub unsafe fn new_from_raw_device(
        device_ptr: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: VideoCodec,
    ) -> Result<Self, EncodeError> {
        unsafe {
            Self::open_device(
                device_ptr,
                width,
                height,
                fps,
                bitrate_kbps,
                codec,
                crate::InputFormat::Bgra,
            )
        }
    }

    unsafe fn open_device(
        device_ptr: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: VideoCodec,
        format: crate::InputFormat,
    ) -> Result<Self, EncodeError> {
        let input_format = match format {
            crate::InputFormat::Bgra => NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            crate::InputFormat::Nv12 => NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12,
        };
        if device_ptr.is_null() {
            return Err(EncodeError::MediaTypeConfigFailed(
                "device_ptr равен null".into(),
            ));
        }
        validate_dimensions(width, height, format)?;
        validate_bitrate_kbps(bitrate_kbps)?;

        // SAFETY: `device_ptr` is a valid non-null `ID3D11Device` COM pointer for this call.
        // `from_raw_borrowed` does not take ownership, and `.cloned()` calls `IUnknown::AddRef`.
        let device_ref: ID3D11Device = unsafe { ID3D11Device::from_raw_borrowed(&device_ptr) }
            .cloned()
            .ok_or(EncodeError::DeviceLost)?;
        ensure_nvidia_adapter(&device_ref)?;
        ensure_multithread_protected(&device_ref)?;

        // 1. Load nvEncodeAPI64.dll strictly from System32 to avoid DLL search-order hijacking.
        // SAFETY: Loading NVIDIA's system driver DLL from System32; all retrieved symbols are
        // called only while `lib` remains owned by `NvencEncoder`.
        let lib: Library = unsafe {
            WindowsLibrary::load_with_flags("nvEncodeAPI64.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
                .map_err(|_e| EncodeError::EncoderNotFound(codec))?
        }
        .into();

        // SAFETY: The exported version function writes one u32, with the library alive.
        let get_version: libloading::Symbol<unsafe extern "C" fn(*mut u32) -> NVENCSTATUS> =
            unsafe { lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0") }
                .map_err(|_| EncodeError::Unsupported("NVENC version query missing"))?;
        let mut driver_version = 0;
        // SAFETY: `get_version` is valid while `lib` is alive and `driver_version` is writable.
        if unsafe { get_version(&mut driver_version) } != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::Unsupported("NVENC version query failed"));
        }
        check_driver_version(driver_version)?;
        // SAFETY: `NvEncodeAPICreateInstance` matches the NVIDIA SDK ABI and `lib` stays alive.
        let create_instance: libloading::Symbol<
            unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS,
        > = unsafe {
            lib.get(b"NvEncodeAPICreateInstance\0")
                .map_err(|_e| EncodeError::EncoderNotFound(codec))?
        };

        let mut fn_list = NV_ENCODE_API_FUNCTION_LIST {
            version: NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        // SAFETY: `fn_list` is zero-initialized with `NV_ENCODE_API_FUNCTION_LIST_VER`.
        let res = unsafe { create_instance(&mut fn_list) };
        if res != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::EncoderNotFound(codec));
        }

        // 2. Открытие сессии D3D11
        let mut session_params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
            device: device_ptr,
            apiVersion: NVENCAPI_VERSION,
            ..Default::default()
        };

        let mut encoder_ptr: *mut c_void = ptr::null_mut();
        let open_fn = fn_list.nvEncOpenEncodeSessionEx.ok_or_else(|| {
            EncodeError::MediaTypeConfigFailed("nvEncOpenEncodeSessionEx отсутствует".into())
        })?;

        // SAFETY: `session_params` references the live `device_ptr` retained in `device_ref`.
        let status = unsafe { open_fn(&mut session_params, &mut encoder_ptr) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(classify_nvenc_error(status, || {
                EncodeError::MediaTypeConfigFailed(format!(
                    "Ошибка открытия сессии NVENC: {:?}",
                    status
                ))
            }));
        }
        if encoder_ptr.is_null() {
            return Err(EncodeError::MediaTypeConfigFailed(
                "nvEncOpenEncodeSessionEx returned null encoder handle".into(),
            ));
        }

        let encode_guid = match codec {
            VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
            VideoCodec::HEVC => NV_ENC_CODEC_HEVC_GUID,
        };

        if let Err(error) = probe_input(
            &fn_list,
            encoder_ptr,
            encode_guid,
            width,
            height,
            input_format,
        ) {
            if let Some(destroy) = fn_list.nvEncDestroyEncoder {
                // SAFETY: No buffers have been registered on this session yet.
                unsafe {
                    let _ = destroy(encoder_ptr);
                }
            }
            return Err(error);
        }

        // 3. Многоуровневое согласование пресета кодирования (P1 -> P2 -> P4 -> Legacy Default)
        let mut encode_config = NV_ENC_CONFIG {
            version: NV_ENC_CONFIG_VER,
            ..Default::default()
        };

        let mut selected_preset = NV_ENC_PRESET_P1_GUID;
        let mut selected_tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        let mut preset_loaded = false;

        if let Some(get_preset_ex) = fn_list.nvEncGetEncodePresetConfigEx {
            let candidates = [
                (
                    NV_ENC_PRESET_P1_GUID,
                    NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                ),
                (
                    NV_ENC_PRESET_P1_GUID,
                    NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
                ),
                (
                    NV_ENC_PRESET_P2_GUID,
                    NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                ),
                (
                    NV_ENC_PRESET_P4_GUID,
                    NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                ),
                (
                    NV_ENC_PRESET_P4_GUID,
                    NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
                ),
            ];

            for &(candidate_preset, candidate_tuning) in &candidates {
                let mut preset_config = NV_ENC_PRESET_CONFIG {
                    version: NV_ENC_PRESET_CONFIG_VER,
                    presetCfg: NV_ENC_CONFIG {
                        version: NV_ENC_CONFIG_VER,
                        ..Default::default()
                    },
                    ..Default::default()
                };

                // SAFETY: `encoder_ptr` is a live session handle and `preset_config` is versioned.
                let status = unsafe {
                    get_preset_ex(
                        encoder_ptr,
                        encode_guid,
                        candidate_preset,
                        candidate_tuning,
                        &mut preset_config,
                    )
                };

                if status == NVENCSTATUS::NV_ENC_SUCCESS {
                    encode_config = preset_config.presetCfg;
                    selected_preset = candidate_preset;
                    selected_tuning = candidate_tuning;
                    preset_loaded = true;
                    tracing::debug!(
                        "NVENC: успешно получен пресет {:08x} с тюнингом {:?}",
                        selected_preset.Data1,
                        selected_tuning
                    );
                    break;
                }
            }
        }

        if !preset_loaded {
            if let Some(get_preset) = fn_list.nvEncGetEncodePresetConfig {
                let legacy_candidates = [
                    NV_ENC_PRESET_LOW_LATENCY_HP_GUID,
                    NV_ENC_PRESET_DEFAULT_GUID,
                ];
                for &cand in &legacy_candidates {
                    let mut preset_config = NV_ENC_PRESET_CONFIG {
                        version: NV_ENC_PRESET_CONFIG_VER,
                        presetCfg: NV_ENC_CONFIG {
                            version: NV_ENC_CONFIG_VER,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    // SAFETY: `encoder_ptr` is a live session handle and `preset_config` is versioned.
                    let status =
                        unsafe { get_preset(encoder_ptr, encode_guid, cand, &mut preset_config) };
                    if status == NVENCSTATUS::NV_ENC_SUCCESS {
                        encode_config = preset_config.presetCfg;
                        selected_preset = cand;
                        selected_tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_UNDEFINED;
                        preset_loaded = true;
                        tracing::info!(
                            "NVENC: применен legacy-пресет {:08x}",
                            selected_preset.Data1
                        );
                        break;
                    }
                }
            }
        }

        if !preset_loaded {
            tracing::warn!("NVENC: не удалось загрузить пресет ни из одного API, используем базовую конфигурацию");
            selected_preset = NV_ENC_PRESET_DEFAULT_GUID;
            selected_tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_UNDEFINED;
        }

        let effective_fps = if fps > 0 { fps } else { 60 };

        // Настройка сверхнизкой задержки: 0 B-фреймов, строгий CBR с 1-кадровым VBV-буфером, IDR по запросу
        encode_config.version = NV_ENC_CONFIG_VER;
        encode_config.profileGUID = NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID;
        // Бесконечный GOP (0xFFFFFFFF): устраняет периодические 2-секундные всплески и пульсацию мутности/ряби
        encode_config.gopLength = 0xFFFFFFFF;
        encode_config.frameIntervalP = 1; // Только I и P кадры, никаких B-кадров!

        apply_low_latency_rc_params(&mut encode_config.rcParams, bitrate_kbps, effective_fps);

        // Кодеко-специфичные настройки: повтор SPS/PPS на IDR, CABAC и цветовое пространство BT.709
        match codec {
            VideoCodec::H264 => {
                // SAFETY: `codec == VideoCodec::H264` selects the H.264 union member.
                let h264 = unsafe { &mut encode_config.encodeCodecConfig.h264Config };
                h264.entropyCodingMode =
                    NV_ENC_H264_ENTROPY_CODING_MODE::NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
                h264.set_repeatSPSPPS(1);
                h264.idrPeriod = 0xFFFFFFFF;
                h264.maxNumRefFrames = 1;

                // Отключаем Intra-Refresh: он вызывал полосу смазывания в динамике
                h264.intraRefreshPeriod = 0;
                h264.intraRefreshCnt = 0;

                h264.h264VUIParameters.videoSignalTypePresentFlag = 1;
                h264.h264VUIParameters.colourDescriptionPresentFlag = 1;
                h264.h264VUIParameters.colourPrimaries =
                    NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                h264.h264VUIParameters.transferCharacteristics =
                    NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                h264.h264VUIParameters.colourMatrix =
                    NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
                h264.h264VUIParameters.videoFullRangeFlag = 0; // Limited range
            }
            VideoCodec::HEVC => {
                // SAFETY: `codec == VideoCodec::HEVC` selects the HEVC union member.
                let hevc = unsafe { &mut encode_config.encodeCodecConfig.hevcConfig };
                hevc.set_repeatSPSPPS(1);
                hevc.idrPeriod = 0xFFFFFFFF;
                hevc.maxNumRefFramesInDPB = 1;

                // Отключаем Intra-Refresh для HEVC
                hevc.intraRefreshPeriod = 0;
                hevc.intraRefreshCnt = 0;

                hevc.hevcVUIParameters.videoSignalTypePresentFlag = 1;
                hevc.hevcVUIParameters.colourDescriptionPresentFlag = 1;
                hevc.hevcVUIParameters.colourPrimaries =
                    NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                hevc.hevcVUIParameters.transferCharacteristics =
                    NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                hevc.hevcVUIParameters.colourMatrix =
                    NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
                hevc.hevcVUIParameters.videoFullRangeFlag = 0; // Limited range
            }
        }

        // 4. Инициализация параметров энкодера
        let mut init_params = NV_ENC_INITIALIZE_PARAMS {
            version: NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: encode_guid,
            presetGUID: selected_preset,
            encodeWidth: width,
            encodeHeight: height,
            darWidth: width,
            darHeight: height,
            frameRateNum: effective_fps,
            frameRateDen: 1,
            enablePTD: 1,
            encodeConfig: &mut encode_config,
            tuningInfo: selected_tuning,
            ..Default::default()
        };

        let init_fn = match fn_list.nvEncInitializeEncoder {
            Some(f) => f,
            None => {
                if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                    // SAFETY: Освобождаем открытую сессию NVENC при ошибке инициализации.
                    unsafe {
                        let _ = destroy_fn(encoder_ptr);
                    }
                }
                return Err(EncodeError::MediaTypeConfigFailed(
                    "nvEncInitializeEncoder отсутствует".into(),
                ));
            }
        };

        // SAFETY: `encoder_ptr` и `init_params` с `encodeConfig` валидны для инициализации NVENC.
        let status = unsafe { init_fn(encoder_ptr, &mut init_params) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                // SAFETY: Освобождаем открытую сессию NVENC при ошибке nvEncInitializeEncoder.
                unsafe {
                    let _ = destroy_fn(encoder_ptr);
                }
            }
            return Err(classify_nvenc_error(status, || {
                EncodeError::MediaTypeConfigFailed(format!(
                    "Ошибка инициализации энкодера: {:?}",
                    status
                ))
            }));
        }

        // 5. Создание выходного буфера для битового потока
        let mut create_bitstream = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };

        let create_bs_fn = match fn_list.nvEncCreateBitstreamBuffer {
            Some(f) => f,
            None => {
                if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                    // SAFETY: Release the initialized session when the bitstream API is missing.
                    unsafe {
                        let _ = destroy_fn(encoder_ptr);
                    }
                }
                return Err(EncodeError::MediaTypeConfigFailed(
                    "nvEncCreateBitstreamBuffer отсутствует".into(),
                ));
            }
        };

        // SAFETY: `encoder_ptr` is initialized and `create_bitstream` is properly versioned.
        let status = unsafe { create_bs_fn(encoder_ptr, &mut create_bitstream) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                // SAFETY: Освобождаем сессию NVENC при ошибке создания битового буфера.
                unsafe {
                    let _ = destroy_fn(encoder_ptr);
                }
            }
            return Err(classify_nvenc_error(status, || {
                EncodeError::MediaTypeConfigFailed(format!(
                    "Ошибка создания битового буфера: {:?}",
                    status
                ))
            }));
        }
        if create_bitstream.bitstreamBuffer.is_null() {
            if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                // SAFETY: Release the session when NVENC returned a null bitstream handle.
                unsafe {
                    let _ = destroy_fn(encoder_ptr);
                }
            }
            return Err(EncodeError::MediaTypeConfigFailed(
                "nvEncCreateBitstreamBuffer returned null bitstream handle".into(),
            ));
        }

        tracing::info!(
            "NVENC Аппаратный энкодер готов: {}x{} @ {} FPS, {} кбит/с, пресет: {:08x}, тюнинг: {:?}, multiPass: {:?}, TemporalAQ: {}, Lookahead: {} (depth={})",
            width,
            height,
            effective_fps,
            bitrate_kbps,
            selected_preset.Data1,
            selected_tuning,
            encode_config.rcParams.multiPass,
            encode_config.rcParams.enableTemporalAQ(),
            encode_config.rcParams.enableLookahead(),
            encode_config.rcParams.lookaheadDepth
        );

        Ok(Self {
            fn_list,
            encoder_ptr,
            device_ptr,
            input_format,
            width,
            height,
            fps: effective_fps,
            codec,
            encode_guid,
            preset_guid: selected_preset,
            selected_tuning,
            output_bitstream: create_bitstream.bitstreamBuffer,
            frame_count: 0,
            encode_config,
            registered_resources: std::collections::HashMap::new(),
            _device_ref: Some(device_ref),
            _lib: lib,
        })
    }

    /// Динамическое одновременное изменение битрейта и частоты кадров (FPS) на лету без перезапуска сессии кодировщика
    pub fn reconfigure(&mut self, new_bitrate_kbps: u32, new_fps: u32) -> Result<(), EncodeError> {
        if self.encoder_ptr.is_null() {
            return Err(EncodeError::DeviceLost);
        }
        validate_bitrate_kbps(new_bitrate_kbps)?;
        let reconfig_fn = self.fn_list.nvEncReconfigureEncoder.ok_or_else(|| {
            EncodeError::MediaTypeConfigFailed("nvEncReconfigureEncoder отсутствует".into())
        })?;

        let candidate_fps = if new_fps > 0 { new_fps } else { 60 };
        let mut candidate_config = self.encode_config;
        apply_cbr_rc_params(
            &mut candidate_config.rcParams,
            new_bitrate_kbps,
            candidate_fps,
        );

        let mut reconfig_params = NV_ENC_RECONFIGURE_PARAMS {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: NV_ENC_INITIALIZE_PARAMS {
                version: NV_ENC_INITIALIZE_PARAMS_VER,
                encodeGUID: self.encode_guid,
                presetGUID: self.preset_guid,
                encodeWidth: self.width,
                encodeHeight: self.height,
                darWidth: self.width,
                darHeight: self.height,
                frameRateNum: candidate_fps,
                frameRateDen: 1,
                enablePTD: 1,
                encodeConfig: &mut candidate_config,
                tuningInfo: self.selected_tuning,
                ..Default::default()
            },
            ..Default::default()
        };

        // SAFETY: `self.encoder_ptr` is non-null and active; `reconfig_params` points to `candidate_config`.
        let status = unsafe { reconfig_fn(self.encoder_ptr, &mut reconfig_params) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(classify_nvenc_error(status, || {
                EncodeError::MediaTypeConfigFailed(format!(
                    "Ошибка reconfigure({} kbps, {} fps): {:?}",
                    new_bitrate_kbps, candidate_fps, status
                ))
            }));
        }

        self.fps = candidate_fps;
        self.encode_config = candidate_config;

        tracing::info!(
            "NVENC параметры успешно перенастроены: {} кбит/с @ {} FPS",
            new_bitrate_kbps,
            candidate_fps
        );
        Ok(())
    }

    /// Разрегистрировать конкретную текстуру из кэша NVENC и освободить её COM-ссылку.
    pub fn unregister_resource(&mut self, texture_ptr: *mut c_void) -> bool {
        let ptr_key = texture_ptr as usize;
        if let Some(entry) = self.registered_resources.remove(&ptr_key) {
            if !self.encoder_ptr.is_null() && !entry.handle.is_null() {
                // SAFETY: `entry.handle` was registered on `self.encoder_ptr`, and `entry._texture_ref`
                // keeps the COM object alive until `nvEncUnregisterResource` returns.
                unsafe {
                    if let Some(unreg_fn) = self.fn_list.nvEncUnregisterResource {
                        let _ = unreg_fn(self.encoder_ptr, entry.handle);
                    }
                }
            }
            drop(entry);
            true
        } else {
            false
        }
    }

    /// Разрегистрировать все закэшированные текстуры в NVENC и освободить их COM-ссылки.
    pub fn clear_registered_resources(&mut self) {
        for (_, entry) in self.registered_resources.drain() {
            if !self.encoder_ptr.is_null() && !entry.handle.is_null() {
                // SAFETY: `entry.handle` was registered on `self.encoder_ptr`, and `entry._texture_ref`
                // keeps the COM object alive until `nvEncUnregisterResource` returns.
                unsafe {
                    if let Some(unreg_fn) = self.fn_list.nvEncUnregisterResource {
                        let _ = unreg_fn(self.encoder_ptr, entry.handle);
                    }
                }
            }
            drop(entry);
        }
    }

    /// Количество закэшированных зарегистрированных ресурсов в NVENC.
    pub fn registered_resource_count(&self) -> usize {
        self.registered_resources.len()
    }

    /// Кодирование одного кадра из текстуры Direct3D 11
    pub fn encode_frame(
        &mut self,
        texture: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, EncodeError> {
        validate_d3d11_texture(
            self.device_ptr,
            self.width,
            self.height,
            self.input_format,
            texture,
        )?;
        // SAFETY: `texture` passed device, format, and geometry checks against this encoder.
        unsafe { self.encode_frame_raw(texture.as_raw(), force_keyframe) }
    }

    /// Кодирование кадра через сырой указатель на ID3D11Texture2D с аллокацией выходного вектора.
    ///
    /// # Safety
    ///
    /// Если `texture_ptr` не равен null, он обязан указывать на живой COM-объект
    /// `ID3D11Texture2D`, созданный на том же `ID3D11Device` и валидный на время вызова.
    pub unsafe fn encode_frame_raw(
        &mut self,
        texture_ptr: *mut c_void,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, EncodeError> {
        if texture_ptr.is_null() {
            return Err(EncodeError::ProcessInputFailed(
                "texture_ptr равен null".into(),
            ));
        }
        let mut data = Vec::new();
        // SAFETY: Контракт `texture_ptr` гарантируется вызывающей стороной настоящего `unsafe fn`.
        let (is_keyframe, latency_us) =
            unsafe { self.encode_frame_raw_into(texture_ptr, force_keyframe, &mut data)? };
        Ok(EncodedFrame {
            data,
            is_keyframe,
            latency_us,
        })
    }

    /// Кодирование кадра через сырой указатель на ID3D11Texture2D в переиспользуемый буфер (Zero-Allocation).
    /// По умолчанию кэширует регистрацию текстуры (подходит для WGC swapchain pool).
    ///
    /// # Safety
    ///
    /// Если `texture_ptr` не равен null, он обязан указывать на живой COM-объект
    /// `ID3D11Texture2D`, созданный на том же `ID3D11Device` и валидный на время вызова.
    pub unsafe fn encode_frame_raw_into(
        &mut self,
        texture_ptr: *mut c_void,
        force_keyframe: bool,
        out_buf: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        if texture_ptr.is_null() {
            return Err(EncodeError::ProcessInputFailed(
                "texture_ptr равен null".into(),
            ));
        }
        // SAFETY: Контракт `texture_ptr` гарантируется вызывающей стороной настоящего `unsafe fn`.
        unsafe { self.encode_frame_raw_into_ex(texture_ptr, force_keyframe, true, out_buf) }
    }

    /// Кодирование кадра через сырой указатель на ID3D11Texture2D с явным управлением кэшированием регистрации.
    ///
    /// - `cache_registration = true` (для WGC swapchain pool): удерживает COM-ссылку `ID3D11Texture2D`
    ///   (AddRef) и кэширует `NV_ENC_REGISTERED_PTR` до явной очистки/eviction или `Drop`.
    /// - `cache_registration = false` (обязательно для DXGI Desktop Duplication): не удерживает COM-ссылку
    ///   и разрегистрирует ресурс в NVENC немедленно перед возвратом (до `ReleaseFrame()`).
    ///
    /// # Safety
    ///
    /// If `texture_ptr` is non-null, it must point to a live `ID3D11Texture2D` COM object created
    /// on the same `ID3D11Device`, with matching dimensions, format, single mip/array/sample
    /// layout, and no concurrent destruction or mutation for the duration of this call.
    /// When `cache_registration` is `true`, the texture must be a reusable pooled surface (never
    /// a transient DXGI Desktop Duplication frame that must be released before the next acquire).
    pub unsafe fn encode_frame_raw_into_ex(
        &mut self,
        texture_ptr: *mut c_void,
        force_keyframe: bool,
        cache_registration: bool,
        out_buf: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
        if self.encoder_ptr.is_null() || self.output_bitstream.is_null() {
            return Err(EncodeError::DeviceLost);
        }
        if texture_ptr.is_null() {
            return Err(EncodeError::ProcessInputFailed(
                "texture_ptr равен null".into(),
            ));
        }

        let t0 = Instant::now();
        let ptr_key = texture_ptr as usize;

        // 1. Регистрация текстуры Direct3D 11 в NVENC (кэшируемая для WGC или одноразовая для DXGI)
        let registered_handle = if cache_registration {
            if let Some(entry) = self.registered_resources.get(&ptr_key) {
                entry.handle
            } else {
                // SAFETY: `texture_ptr` — валидный ненулевой COM-указатель ID3D11Texture2D на время вызова.
                // `from_raw_borrowed` не забирает владение, `.clone()` вызывает AddRef.
                let texture_ref = unsafe {
                    ID3D11Texture2D::from_raw_borrowed(&texture_ptr)
                        .cloned()
                        .ok_or_else(|| {
                            EncodeError::ProcessInputFailed(
                                "Невалидный указатель ID3D11Texture2D".into(),
                            )
                        })?
                };

                // Ограничиваем размер кэша дескрипторов (размер пула WGC обычно 2-4) до новой регистрации
                if self.registered_resources.len() >= 8 {
                    self.clear_registered_resources();
                }

                let handle = self.register_d3d11_texture(texture_ptr)?;
                self.registered_resources.insert(
                    ptr_key,
                    RegisteredTexture {
                        handle,
                        _texture_ref: texture_ref,
                    },
                );
                handle
            }
        } else {
            // Если адрес ранее был закэширован (например, при смене режима), освобождаем старую запись
            if self.registered_resources.contains_key(&ptr_key) {
                self.unregister_resource(texture_ptr);
            }
            self.register_d3d11_texture(texture_ptr)?
        };

        // Вспомогательная очистка незакэшированного или повреждённого дескриптора при ошибке
        let cleanup_registration =
            |enc: &mut Self, handle: NV_ENC_REGISTERED_PTR, evict_cached: bool| {
                if cache_registration {
                    if evict_cached {
                        enc.unregister_resource(texture_ptr);
                    }
                } else if !enc.encoder_ptr.is_null() && !handle.is_null() {
                    // SAFETY: `handle` был зарегистрирован на `enc.encoder_ptr` в текущем вызове.
                    unsafe {
                        if let Some(unreg_fn) = enc.fn_list.nvEncUnregisterResource {
                            let _ = unreg_fn(enc.encoder_ptr, handle);
                        }
                    }
                }
            };

        // 2. Отображаем ресурс для входа энкодера
        let mut map_resource = NV_ENC_MAP_INPUT_RESOURCE {
            version: NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: registered_handle,
            ..Default::default()
        };

        let map_fn = match self.fn_list.nvEncMapInputResource {
            Some(f) => f,
            None => {
                cleanup_registration(self, registered_handle, true);
                return Err(EncodeError::ProcessInputFailed(
                    "nvEncMapInputResource отсутствует".into(),
                ));
            }
        };

        // SAFETY: `self.encoder_ptr` и `registered_handle` валидны для текущей сессии NVENC.
        let status = unsafe { map_fn(self.encoder_ptr, &mut map_resource) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            cleanup_registration(self, registered_handle, true);
            return Err(classify_nvenc_error(status, || {
                EncodeError::ProcessInputFailed(format!("Ошибка маппинга ресурса: {:?}", status))
            }));
        }

        let input_buffer = map_resource.mappedResource;
        if input_buffer.is_null() {
            cleanup_registration(self, registered_handle, true);
            return Err(EncodeError::ProcessInputFailed(
                "nvEncMapInputResource returned null mappedResource".into(),
            ));
        }

        // 3. Запуск кодирования кадра
        let mut pic_params = NV_ENC_PIC_PARAMS {
            version: NV_ENC_PIC_PARAMS_VER,
            inputWidth: self.width,
            inputHeight: self.height,
            // The Direct3D resource owns its row layout.
            inputPitch: 0,
            inputBuffer: input_buffer,
            outputBitstream: self.output_bitstream,
            bufferFmt: self.input_format,
            pictureStruct: NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME,
            inputTimeStamp: self.frame_count,
            encodePicFlags: if force_keyframe {
                NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32
                    | NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32
            } else {
                0
            },
            ..Default::default()
        };

        let encode_fn = match self.fn_list.nvEncEncodePicture {
            Some(f) => f,
            None => {
                // SAFETY: Освобождаем замапленный ресурс при отсутствии nvEncEncodePicture.
                unsafe {
                    if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                        let _ = unmap_fn(self.encoder_ptr, input_buffer);
                    }
                }
                cleanup_registration(self, registered_handle, true);
                return Err(EncodeError::ProcessInputFailed(
                    "nvEncEncodePicture отсутствует".into(),
                ));
            }
        };

        // SAFETY: `pic_params` содержит валидный замапленный `input_buffer` и `output_bitstream`.
        let status = unsafe { encode_fn(self.encoder_ptr, &mut pic_params) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            // SAFETY: Очистка замапленного ресурса и разрегистрация дескриптора при ошибке
            unsafe {
                if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                    let _ = unmap_fn(self.encoder_ptr, input_buffer);
                }
            }
            cleanup_registration(self, registered_handle, true);
            if status == NVENCSTATUS::NV_ENC_ERR_ENCODER_BUSY {
                return Err(EncodeError::Busy);
            }
            return Err(classify_nvenc_error(status, || {
                EncodeError::ProcessOutputFailed(format!("Ошибка encode_picture: {:?}", status))
            }));
        }

        // 4. Блокируем битовый поток для чтения сжатых данных
        let mut lock_bitstream = NV_ENC_LOCK_BITSTREAM {
            version: NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.output_bitstream,
            ..Default::default()
        };
        lock_bitstream.set_doNotWait(0); // Ждем завершения кадра на GPU

        let lock_fn = match self.fn_list.nvEncLockBitstream {
            Some(f) => f,
            None => {
                // SAFETY: Обязательно размапливаем input_buffer и освобождаем регистрацию.
                unsafe {
                    if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                        let _ = unmap_fn(self.encoder_ptr, input_buffer);
                    }
                }
                cleanup_registration(self, registered_handle, true);
                return Err(EncodeError::ProcessOutputFailed(
                    "nvEncLockBitstream отсутствует".into(),
                ));
            }
        };

        // SAFETY: `output_bitstream` валиден и заполнен предыдущим успешным `nvEncEncodePicture`.
        let status = unsafe { lock_fn(self.encoder_ptr, &mut lock_bitstream) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            // SAFETY: Обязательно размапливаем input_buffer при сбое LockBitstream
            unsafe {
                if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                    let _ = unmap_fn(self.encoder_ptr, input_buffer);
                }
            }
            cleanup_registration(self, registered_handle, true);
            return Err(classify_nvenc_error(status, || {
                EncodeError::ProcessOutputFailed(format!("Ошибка lock_bitstream: {:?}", status))
            }));
        }

        out_buf.clear();
        if lock_bitstream.bitstreamSizeInBytes == 0 || lock_bitstream.bitstreamBufferPtr.is_null() {
            let msg = if lock_bitstream.bitstreamSizeInBytes == 0 {
                "NVENC returned an empty bitstream"
            } else {
                "NVENC lock_bitstream returned null bitstreamBufferPtr with non-zero size"
            };
            // SAFETY: Unlock bitstream and unmap input buffer before returning the error.
            unsafe {
                if let Some(unlock_fn) = self.fn_list.nvEncUnlockBitstream {
                    let _ = unlock_fn(self.encoder_ptr, self.output_bitstream);
                }
                if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                    let _ = unmap_fn(self.encoder_ptr, input_buffer);
                }
            }
            cleanup_registration(self, registered_handle, false);
            return Err(EncodeError::ProcessOutputFailed(msg.into()));
        }

        // SAFETY: `bitstreamBufferPtr` is non-null, `bitstreamSizeInBytes > 0`,
        // and the mapped memory remains valid until `nvEncUnlockBitstream`.
        let slice = unsafe {
            std::slice::from_raw_parts(
                lock_bitstream.bitstreamBufferPtr as *const u8,
                lock_bitstream.bitstreamSizeInBytes as usize,
            )
        };
        out_buf.extend_from_slice(slice);

        let intra = matches!(
            lock_bitstream.pictureType,
            NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR | NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_I
        );

        // 5. Разблокировка битового потока и размапливание входного ресурса
        // SAFETY: Парные вызовы UnlockBitstream и UnmapInputResource после завершения чтения битового потока.
        unsafe {
            if let Some(unlock_fn) = self.fn_list.nvEncUnlockBitstream {
                let _ = unlock_fn(self.encoder_ptr, self.output_bitstream);
            }
            if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                let _ = unmap_fn(self.encoder_ptr, input_buffer);
            }
        }

        // Для DXGI (cache_registration == false) немедленно разрегистрируем текстуру до ReleaseFrame()
        if !cache_registration {
            // SAFETY: Ресурс уже размаплен и принадлежит текущей сессии NVENC.
            unsafe {
                if let Some(unreg_fn) = self.fn_list.nvEncUnregisterResource {
                    let _ = unreg_fn(self.encoder_ptr, registered_handle);
                }
            }
        }

        self.frame_count += 1;
        let is_keyframe = (force_keyframe || intra) && has_refresh_headers(self.codec, out_buf);
        let latency_us = t0.elapsed().as_micros() as u64;

        Ok((is_keyframe, latency_us))
    }

    fn register_d3d11_texture(
        &mut self,
        texture_ptr: *mut c_void,
    ) -> Result<NV_ENC_REGISTERED_PTR, EncodeError> {
        let mut register_resource = NV_ENC_REGISTER_RESOURCE {
            version: NV_ENC_REGISTER_RESOURCE_VER,
            resourceType: NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
            width: self.width,
            height: self.height,
            // The Direct3D resource owns its row layout.
            pitch: 0,
            resourceToRegister: texture_ptr,
            bufferFormat: self.input_format,
            ..Default::default()
        };

        let reg_fn = self.fn_list.nvEncRegisterResource.ok_or_else(|| {
            EncodeError::ProcessInputFailed("nvEncRegisterResource отсутствует".into())
        })?;

        // SAFETY: `self.encoder_ptr` и `texture_ptr` (ненулевой ID3D11Texture2D на том же D3D11Device) валидны.
        let status = unsafe { reg_fn(self.encoder_ptr, &mut register_resource) };
        if status == NVENCSTATUS::NV_ENC_SUCCESS {
            if register_resource.registeredResource.is_null() {
                return Err(EncodeError::ProcessInputFailed(
                    "nvEncRegisterResource returned null handle".into(),
                ));
            }
            return Ok(register_resource.registeredResource);
        }
        if is_device_lost_status(status) {
            return Err(EncodeError::DeviceLost);
        }

        // Retry once after evicting cached registrations (for example, when hitting driver slot limits).
        self.clear_registered_resources();
        // SAFETY: Повторная регистрация на валидных `self.encoder_ptr` и `texture_ptr`.
        let retry_status = unsafe { reg_fn(self.encoder_ptr, &mut register_resource) };
        if retry_status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(classify_nvenc_error(retry_status, || {
                EncodeError::ProcessInputFailed(format!(
                    "Ошибка регистрации текстуры: {:?}",
                    retry_status
                ))
            }));
        }
        if register_resource.registeredResource.is_null() {
            return Err(EncodeError::ProcessInputFailed(
                "nvEncRegisterResource returned null handle after retry".into(),
            ));
        }
        Ok(register_resource.registeredResource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_from_raw_device_rejects_null() {
        // SAFETY: Проверяем явную обработку null-указателя без разыменования.
        let res = unsafe {
            NvencEncoder::new_from_raw_device(
                ptr::null_mut(),
                1920,
                1080,
                60,
                20_000,
                VideoCodec::H264,
            )
        };
        assert!(res.is_err());
    }

    #[test]
    fn random_access_requires_headers_and_idr() {
        let avc = [0, 0, 0, 1, 103, 2, 0, 0, 1, 104, 4, 0, 0, 1, 101, 2];
        assert!(has_refresh_headers(VideoCodec::H264, &avc));
        assert!(!has_refresh_headers(VideoCodec::H264, &avc[6..]));
        let mut non_idr = avc;
        non_idr[14] = 97;
        assert!(!has_refresh_headers(VideoCodec::H264, &non_idr));
        let hevc = [
            0, 0, 1, 64, 1, 4, 0, 0, 1, 66, 1, 4, 0, 0, 1, 68, 1, 4, 0, 0, 1, 40, 1, 2,
        ];
        assert!(has_refresh_headers(VideoCodec::HEVC, &hevc));
        assert!(!has_refresh_headers(VideoCodec::HEVC, &hevc[6..]));
        assert!(!has_refresh_headers(VideoCodec::HEVC, &hevc[..23]));
    }

    #[test]
    fn driver_version_boundary() {
        let required = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
        assert!(check_driver_version(required - 1).is_err());
        assert!(check_driver_version(required).is_ok());
        assert!(check_driver_version(required + 16).is_ok());
    }

    #[test]
    fn test_strict_cbr_rc_params() {
        let mut rc = NV_ENC_RC_PARAMS::default();
        rc.set_enableMaxQP(1);
        apply_cbr_rc_params(&mut rc, 30_000, 60);

        assert_eq!(
            rc.rateControlMode,
            NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR
        );
        assert_eq!(rc.averageBitRate, 30_000_000);
        assert_eq!(rc.maxBitRate, 30_000_000);
        assert_eq!(rc.vbvBufferSize, 500_000);
        assert_eq!(rc.vbvInitialDelay, 500_000);
        assert_eq!(rc.enableMaxQP(), 0);
        assert_eq!(rc.zeroReorderDelay(), 1);
    }

    #[test]
    fn validate_d3d11_texture_checks_device_dimensions_and_format() {
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION},
            Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC},
        };

        let make_warp = || -> ID3D11Device {
            let mut dev = None;
            // SAFETY: WARP device creation writes a valid interface or returns an error.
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
                    None,
                )
                .unwrap();
            }
            dev.unwrap()
        };
        let make_tex = |dev: &ID3D11Device, w: u32, h: u32, fmt: DXGI_FORMAT, mips: u32| {
            let mut tex = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: mips,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            // SAFETY: `dev` is a live WARP device and `desc` describes a valid 2D texture.
            unsafe {
                dev.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            }
            tex.unwrap()
        };

        let dev_a = make_warp();
        let dev_b = make_warp();
        let ok_bgra = make_tex(&dev_a, 320, 240, DXGI_FORMAT_B8G8R8A8_UNORM, 1);
        let wrong_dev = make_tex(&dev_b, 320, 240, DXGI_FORMAT_B8G8R8A8_UNORM, 1);
        let wrong_size = make_tex(&dev_a, 640, 480, DXGI_FORMAT_B8G8R8A8_UNORM, 1);
        let wrong_fmt = make_tex(&dev_a, 320, 240, DXGI_FORMAT_R8G8B8A8_UNORM, 1);
        let wrong_mips = make_tex(&dev_a, 320, 240, DXGI_FORMAT_B8G8R8A8_UNORM, 2);

        assert!(validate_d3d11_texture(
            dev_a.as_raw(),
            320,
            240,
            NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            &ok_bgra,
        )
        .is_ok());
        assert!(matches!(
            validate_d3d11_texture(
                dev_a.as_raw(),
                320,
                240,
                NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                &wrong_dev,
            ),
            Err(EncodeError::DeviceLost)
        ));
        assert!(matches!(
            validate_d3d11_texture(
                dev_a.as_raw(),
                320,
                240,
                NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                &wrong_size,
            ),
            Err(EncodeError::Unsupported(_))
        ));
        assert!(matches!(
            validate_d3d11_texture(
                dev_a.as_raw(),
                320,
                240,
                NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                &wrong_fmt,
            ),
            Err(EncodeError::Unsupported(_))
        ));
        assert!(matches!(
            validate_d3d11_texture(
                dev_a.as_raw(),
                320,
                240,
                NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                &wrong_mips,
            ),
            Err(EncodeError::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_non_nvidia_adapter_and_unprotected_context() {
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION},
        };
        let mut dev = None;
        // SAFETY: Creates a local WARP device for read-only adapter and protection checks.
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
                None,
            )
            .unwrap();
        }
        let dev = dev.unwrap();
        assert!(matches!(
            ensure_nvidia_adapter(&dev),
            Err(EncodeError::Unsupported("non-NVIDIA D3D11 adapter"))
        ));
        assert!(matches!(
            ensure_multithread_protected(&dev),
            Err(EncodeError::Unsupported("unprotected D3D11 context"))
        ));
    }

    #[test]
    fn rejects_invalid_dimensions_and_bitrate() {
        assert!(validate_dimensions(0, 720, crate::InputFormat::Bgra).is_err());
        assert!(validate_dimensions(1280, 0, crate::InputFormat::Nv12).is_err());
        assert!(validate_dimensions(1365, 767, crate::InputFormat::Nv12).is_err());
        assert!(validate_dimensions(1366, 768, crate::InputFormat::Nv12).is_ok());
        assert!(validate_dimensions(1365, 767, crate::InputFormat::Bgra).is_ok());
        assert!(validate_bitrate_kbps(0).is_err());
        assert!(validate_bitrate_kbps(MAX_BITRATE_KBPS + 1).is_err());
        assert!(validate_bitrate_kbps(1).is_ok());
        assert!(validate_bitrate_kbps(MAX_BITRATE_KBPS).is_ok());
    }

    #[test]
    fn low_latency_rc_params_disable_multipass_temporal_aq_and_lookahead() {
        let mut rc = NV_ENC_RC_PARAMS {
            multiPass: NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION,
            lookaheadDepth: 16,
            ..Default::default()
        };
        rc.set_enableTemporalAQ(1);
        rc.set_enableLookahead(1);
        apply_low_latency_rc_params(&mut rc, 12_000, 60);

        assert_eq!(rc.multiPass, NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED);
        assert_eq!(rc.enableTemporalAQ(), 0);
        assert_eq!(rc.enableLookahead(), 0);
        assert_eq!(rc.lookaheadDepth, 0);
        assert_eq!(rc.enableAQ(), 1);
        assert_eq!(rc.aqStrength(), 1);
        assert_eq!(
            rc.rateControlMode,
            NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR
        );
    }

    #[test]
    fn device_lost_and_cleanup_behavior_with_mock_api() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION},
            Dxgi::Common::DXGI_SAMPLE_DESC,
        };

        thread_local! {
            static RECONFIG_STATUS: std::cell::Cell<NVENCSTATUS> = const { std::cell::Cell::new(NVENCSTATUS::NV_ENC_SUCCESS) };
            static REGISTER_STATUS: std::cell::Cell<NVENCSTATUS> = const { std::cell::Cell::new(NVENCSTATUS::NV_ENC_SUCCESS) };
            static MAP_STATUS: std::cell::Cell<NVENCSTATUS> = const { std::cell::Cell::new(NVENCSTATUS::NV_ENC_SUCCESS) };
            static ENCODE_STATUS: std::cell::Cell<NVENCSTATUS> = const { std::cell::Cell::new(NVENCSTATUS::NV_ENC_SUCCESS) };
            static LOCK_STATUS: std::cell::Cell<NVENCSTATUS> = const { std::cell::Cell::new(NVENCSTATUS::NV_ENC_SUCCESS) };
            static LOCK_SIZE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        static REGISTER_CALLS: AtomicUsize = AtomicUsize::new(0);
        static UNREGISTER_CALLS: AtomicUsize = AtomicUsize::new(0);
        static UNMAP_CALLS: AtomicUsize = AtomicUsize::new(0);
        static UNLOCK_CALLS: AtomicUsize = AtomicUsize::new(0);
        static DESTROY_BS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static DESTROY_ENC_CALLS: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "C" fn mock_reconfig(
            _: *mut c_void,
            _: *mut NV_ENC_RECONFIGURE_PARAMS,
        ) -> NVENCSTATUS {
            RECONFIG_STATUS.get()
        }
        unsafe extern "C" fn mock_register(
            _: *mut c_void,
            params: *mut NV_ENC_REGISTER_RESOURCE,
        ) -> NVENCSTATUS {
            REGISTER_CALLS.fetch_add(1, Ordering::Relaxed);
            let status = REGISTER_STATUS.get();
            if status == NVENCSTATUS::NV_ENC_SUCCESS {
                // SAFETY: `encode_frame_raw_into_ex` passes a valid stack `NV_ENC_REGISTER_RESOURCE`.
                unsafe { (*params).registeredResource = std::ptr::dangling_mut::<c_void>() };
            }
            status
        }
        unsafe extern "C" fn mock_unregister(
            _: *mut c_void,
            _: NV_ENC_REGISTERED_PTR,
        ) -> NVENCSTATUS {
            UNREGISTER_CALLS.fetch_add(1, Ordering::Relaxed);
            NVENCSTATUS::NV_ENC_SUCCESS
        }
        unsafe extern "C" fn mock_map(
            _: *mut c_void,
            params: *mut NV_ENC_MAP_INPUT_RESOURCE,
        ) -> NVENCSTATUS {
            let status = MAP_STATUS.get();
            if status == NVENCSTATUS::NV_ENC_SUCCESS {
                // SAFETY: `encode_frame_raw_into_ex` passes a valid stack `NV_ENC_MAP_INPUT_RESOURCE`.
                unsafe { (*params).mappedResource = std::ptr::dangling_mut::<c_void>() };
            }
            status
        }
        unsafe extern "C" fn mock_unmap(_: *mut c_void, _: NV_ENC_INPUT_PTR) -> NVENCSTATUS {
            UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
            NVENCSTATUS::NV_ENC_SUCCESS
        }
        unsafe extern "C" fn mock_encode(_: *mut c_void, _: *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS {
            ENCODE_STATUS.get()
        }
        unsafe extern "C" fn mock_lock(
            _: *mut c_void,
            params: *mut NV_ENC_LOCK_BITSTREAM,
        ) -> NVENCSTATUS {
            let status = LOCK_STATUS.get();
            if status == NVENCSTATUS::NV_ENC_SUCCESS {
                // SAFETY: `encode_frame_raw_into_ex` passes a valid stack `NV_ENC_LOCK_BITSTREAM`.
                unsafe {
                    (*params).bitstreamSizeInBytes = LOCK_SIZE.get();
                    (*params).bitstreamBufferPtr = if LOCK_SIZE.get() == 0 {
                        std::ptr::dangling_mut::<c_void>()
                    } else {
                        ptr::null_mut()
                    };
                }
            }
            status
        }
        unsafe extern "C" fn mock_unlock(_: *mut c_void, _: NV_ENC_OUTPUT_PTR) -> NVENCSTATUS {
            UNLOCK_CALLS.fetch_add(1, Ordering::Relaxed);
            NVENCSTATUS::NV_ENC_SUCCESS
        }
        unsafe extern "C" fn mock_destroy_bs(_: *mut c_void, _: NV_ENC_OUTPUT_PTR) -> NVENCSTATUS {
            DESTROY_BS_CALLS.fetch_add(1, Ordering::Relaxed);
            NVENCSTATUS::NV_ENC_SUCCESS
        }
        unsafe extern "C" fn mock_destroy_enc(_: *mut c_void) -> NVENCSTATUS {
            DESTROY_ENC_CALLS.fetch_add(1, Ordering::Relaxed);
            NVENCSTATUS::NV_ENC_SUCCESS
        }

        let make_mock = |enc_ptr: *mut c_void, bs_ptr: *mut c_void| {
            // SAFETY: kernel32.dll is a standard System32 library; mock callbacks never dereference handles.
            let lib: Library = unsafe {
                WindowsLibrary::load_with_flags("kernel32.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
                    .unwrap()
            }
            .into();
            NvencEncoder {
                fn_list: NV_ENCODE_API_FUNCTION_LIST {
                    version: NV_ENCODE_API_FUNCTION_LIST_VER,
                    nvEncReconfigureEncoder: Some(mock_reconfig),
                    nvEncRegisterResource: Some(mock_register),
                    nvEncUnregisterResource: Some(mock_unregister),
                    nvEncMapInputResource: Some(mock_map),
                    nvEncUnmapInputResource: Some(mock_unmap),
                    nvEncEncodePicture: Some(mock_encode),
                    nvEncLockBitstream: Some(mock_lock),
                    nvEncUnlockBitstream: Some(mock_unlock),
                    nvEncDestroyBitstreamBuffer: Some(mock_destroy_bs),
                    nvEncDestroyEncoder: Some(mock_destroy_enc),
                    ..Default::default()
                },
                encoder_ptr: enc_ptr,
                device_ptr: ptr::null_mut(),
                input_format: NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12,
                width: 320,
                height: 240,
                fps: 60,
                codec: VideoCodec::H264,
                encode_guid: NV_ENC_CODEC_H264_GUID,
                preset_guid: NV_ENC_PRESET_P1_GUID,
                selected_tuning: NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                output_bitstream: bs_ptr,
                frame_count: 0,
                encode_config: NV_ENC_CONFIG::default(),
                registered_resources: std::collections::HashMap::new(),
                _device_ref: None,
                _lib: lib,
            }
        };

        let mut dev = None;
        let mut tex = None;
        // SAFETY: Creates a WARP device and NV12 texture for exercising mock callbacks safely.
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
                None,
            )
            .unwrap();
            let dev = dev.as_ref().unwrap();
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 320,
                    Height: 240,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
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
        let tex = tex.unwrap();
        let mut out = Vec::new();

        // Null encoder_ptr in Drop must skip destroying bitstream and encoder handles.
        {
            let _null_enc = make_mock(ptr::null_mut(), std::ptr::dangling_mut::<c_void>());
        }
        assert_eq!(DESTROY_BS_CALLS.load(Ordering::Relaxed), 0);
        assert_eq!(DESTROY_ENC_CALLS.load(Ordering::Relaxed), 0);

        let mut enc = make_mock(
            std::ptr::dangling_mut::<c_void>(),
            std::ptr::dangling_mut::<c_void>(),
        );
        for status in [
            NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST,
            NVENCSTATUS::NV_ENC_ERR_INVALID_DEVICE,
            NVENCSTATUS::NV_ENC_ERR_INVALID_ENCODERDEVICE,
        ] {
            RECONFIG_STATUS.set(status);
            assert!(matches!(
                enc.reconfigure(8_000, 60),
                Err(EncodeError::DeviceLost)
            ));
        }

        // RegisterResource device loss returns immediately without retrying.
        REGISTER_CALLS.store(0, Ordering::Relaxed);
        REGISTER_STATUS.set(NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST);
        // SAFETY: `tex` is a live WARP texture matching `enc` dimensions; mock never dereferences it.
        let res = unsafe { enc.encode_frame_raw_into_ex(tex.as_raw(), true, true, &mut out) };
        assert!(matches!(res, Err(EncodeError::DeviceLost)));
        assert_eq!(REGISTER_CALLS.load(Ordering::Relaxed), 1);
        REGISTER_STATUS.set(NVENCSTATUS::NV_ENC_SUCCESS);

        // MapInputResource device loss evicts cached registration.
        MAP_STATUS.set(NVENCSTATUS::NV_ENC_ERR_INVALID_DEVICE);
        let res = unsafe { enc.encode_frame_raw_into_ex(tex.as_raw(), true, true, &mut out) };
        assert!(matches!(res, Err(EncodeError::DeviceLost)));
        assert_eq!(enc.registered_resource_count(), 0);
        MAP_STATUS.set(NVENCSTATUS::NV_ENC_SUCCESS);

        // EncodePicture device loss unmaps and evicts cached registration.
        UNMAP_CALLS.store(0, Ordering::Relaxed);
        ENCODE_STATUS.set(NVENCSTATUS::NV_ENC_ERR_INVALID_ENCODERDEVICE);
        let res = unsafe { enc.encode_frame_raw_into_ex(tex.as_raw(), true, true, &mut out) };
        assert!(matches!(res, Err(EncodeError::DeviceLost)));
        assert_eq!(UNMAP_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(enc.registered_resource_count(), 0);
        ENCODE_STATUS.set(NVENCSTATUS::NV_ENC_SUCCESS);

        // LockBitstream failure evicts cached registration and classifies DeviceLost.
        UNMAP_CALLS.store(0, Ordering::Relaxed);
        LOCK_STATUS.set(NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST);
        let res = unsafe { enc.encode_frame_raw_into_ex(tex.as_raw(), true, true, &mut out) };
        assert!(matches!(res, Err(EncodeError::DeviceLost)));
        assert_eq!(UNMAP_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(enc.registered_resource_count(), 0);

        // Empty bitstream is rejected after unlock and unmap.
        LOCK_STATUS.set(NVENCSTATUS::NV_ENC_SUCCESS);
        LOCK_SIZE.set(0);
        UNLOCK_CALLS.store(0, Ordering::Relaxed);
        UNMAP_CALLS.store(0, Ordering::Relaxed);
        let res = unsafe { enc.encode_frame_raw_into_ex(tex.as_raw(), true, false, &mut out) };
        assert!(matches!(res, Err(EncodeError::ProcessOutputFailed(_))));
        assert_eq!(UNLOCK_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(UNMAP_CALLS.load(Ordering::Relaxed), 1);

        drop(enc);
        assert_eq!(DESTROY_BS_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(DESTROY_ENC_CALLS.load(Ordering::Relaxed), 1);
        assert!(UNREGISTER_CALLS.load(Ordering::Relaxed) > 0);
    }

    #[test]
    #[ignore = "requires NVIDIA hardware with NVENC"]
    fn nvenc_system32_load_odd_m16_and_reconfigure_smoke() {
        use windows::Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION},
            Dxgi::Common::DXGI_SAMPLE_DESC,
        };

        let mut device = None;
        // SAFETY: Creates a local hardware D3D11 device for encoding smoke checks.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let dev = device.as_ref().unwrap();
            let mt = dev
                .GetImmediateContext()
                .unwrap()
                .cast::<ID3D11Multithread>()
                .unwrap();
            let _ = mt.SetMultithreadProtected(true);
        }
        let device = device.unwrap();

        for (w, h) in [(1366u32, 768u32), (1920u32, 1080u32)] {
            let mut texture = None;
            // SAFETY: Allocates a non-multisampled BGRA8 texture matching encoder dimensions.
            unsafe {
                device
                    .CreateTexture2D(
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
                        Some(&mut texture),
                    )
                    .unwrap();
            }
            let texture = texture.unwrap();
            let mut enc = NvencEncoder::new(&device, w, h, 60, 8_000, VideoCodec::H264).unwrap();
            assert_eq!(
                enc.encode_config.rcParams.multiPass,
                NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED
            );
            assert_eq!(enc.encode_config.rcParams.enableTemporalAQ(), 0);
            assert_eq!(enc.encode_config.rcParams.enableLookahead(), 0);
            assert_eq!(enc.encode_config.rcParams.lookaheadDepth, 0);

            let idr = enc.encode_frame(&texture, true).unwrap();
            assert!(idr.is_keyframe && !idr.data.is_empty());
            assert!(has_refresh_headers(VideoCodec::H264, &idr.data));
            let p1 = enc.encode_frame(&texture, false).unwrap();
            assert!(!p1.data.is_empty());
            enc.reconfigure(4_000, 30).unwrap();
            let idr2 = enc.encode_frame(&texture, true).unwrap();
            assert!(idr2.is_keyframe && !idr2.data.is_empty());
            eprintln!(
                "nvenc {w}x{h} idr={}B/{}us p={}B/{}us reconf_idr={}B/{}us",
                idr.data.len(),
                idr.latency_us,
                p1.data.len(),
                p1.latency_us,
                idr2.data.len(),
                idr2.latency_us
            );
        }
    }
}
