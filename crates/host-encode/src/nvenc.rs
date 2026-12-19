use core_protocol::VideoCodec;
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
fn has_refresh_headers(codec: VideoCodec, data: &[u8]) -> bool {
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

// SAFETY: NvencEncoder владеет эксклюзивным доступом к сессии NVENC и требует &mut self для кодирования/перенастройки.
// COM-ссылки ID3D11Device / ID3D11Texture2D потокобезопасны для AddRef/Release и передачи между потоками.
unsafe impl Send for NvencEncoder {}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        // 1. Сначала разрегистрируем все закэшированные ресурсы, пока COM-ссылки текстур и устройства живы.
        self.clear_registered_resources();
        // SAFETY: Выходной буфер потока и сессия энкодера уничтожаются в обратном порядке;
        // `_device_ref` и `_lib` гарантированно остаются живыми до завершения `Drop::drop`.
        unsafe {
            if !self.output_bitstream.is_null() {
                if let Some(destroy_bitstream) = self.fn_list.nvEncDestroyBitstreamBuffer {
                    let _ = destroy_bitstream(self.encoder_ptr, self.output_bitstream);
                }
            }
            if !self.encoder_ptr.is_null() {
                if let Some(destroy_encoder) = self.fn_list.nvEncDestroyEncoder {
                    let _ = destroy_encoder(self.encoder_ptr);
                }
            }
        }
    }
}

/// Применяет строгий CBR rate control с 1-кадровым VBV-буфером без maxQP-всплесков.
fn apply_cbr_rc_params(rc: &mut NV_ENC_RC_PARAMS, bitrate_kbps: u32, fps: u32) {
    let effective_fps = fps.max(1);
    let avg_bitrate = bitrate_kbps.saturating_mul(1000);
    let vbv_size = avg_bitrate / effective_fps;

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

        // SAFETY: `device_ptr` — валидный ненулевой COM-указатель ID3D11Device на время вызова.
        // `from_raw_borrowed` не переносит владение, а `.clone()` вызывает IUnknown::AddRef.
        let device_ref: Option<ID3D11Device> =
            unsafe { ID3D11Device::from_raw_borrowed(&device_ptr).cloned() };

        // Defense-in-depth: ensure the device's immediate context is multithread-protected
        // before opening an NVENC session that may execute on a dedicated worker thread.
        if let Some(ref dev) = device_ref {
            if let Ok(ctx) = unsafe { dev.GetImmediateContext() } {
                if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                }
            }
        }

        // 1. Загрузка DLL
        let lib = unsafe {
            Library::new("nvEncodeAPI64.dll").map_err(|_e| EncodeError::EncoderNotFound(codec))?
        };

        // SAFETY: The exported version function writes one u32, with the library alive.
        let get_version: libloading::Symbol<unsafe extern "C" fn(*mut u32) -> NVENCSTATUS> =
            unsafe { lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0") }
                .map_err(|_| EncodeError::Unsupported("NVENC version query missing"))?;
        let mut driver_version = 0;
        if unsafe { get_version(&mut driver_version) } != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::Unsupported("NVENC version query failed"));
        }
        check_driver_version(driver_version)?;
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

        let status = unsafe { open_fn(&mut session_params, &mut encoder_ptr) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::MediaTypeConfigFailed(format!(
                "Ошибка открытия сессии NVENC: {:?}",
                status
            )));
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

        apply_cbr_rc_params(&mut encode_config.rcParams, bitrate_kbps, effective_fps);

        // Двухпроходное кодирование с четвертным разрешением (Two-Pass Quarter Resolution):
        // может не поддерживаться на Maxwell/Pascal или HEVC — при ошибке init выполним откат.
        encode_config.rcParams.multiPass = NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION;

        // Аппаратное адаптивное квантование: включаем Temporal AQ только при поддержке GPU/кодека.
        let temporal_aq_supported = query_encode_cap(
            &fn_list,
            encoder_ptr,
            encode_guid,
            NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_TEMPORAL_AQ,
        ) > 0;
        encode_config.rcParams.set_enableAQ(1);
        encode_config.rcParams.set_aqStrength(1); // Деликатный Spatial AQ без зернистости
        encode_config
            .rcParams
            .set_enableTemporalAQ(u32::from(temporal_aq_supported));

        encode_config.rcParams.minQP = NV_ENC_QP {
            qpInterP: 10,
            qpInterB: 10,
            qpIntra: 10,
        };
        encode_config.rcParams.set_enableMinQP(1);

        // Кодеко-специфичные настройки: повтор SPS/PPS на IDR, CABAC и цветовое пространство BT.709
        match codec {
            VideoCodec::H264 => {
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

        // 4. Инициализация параметров энкодера (с откатом multiPass / Temporal AQ при NV_ENC_ERR_UNSUPPORTED_PARAM)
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
        let mut status = unsafe { init_fn(encoder_ptr, &mut init_params) };
        if status == NVENCSTATUS::NV_ENC_ERR_UNSUPPORTED_PARAM
            || status == NVENCSTATUS::NV_ENC_ERR_INVALID_PARAM
        {
            tracing::warn!(
                "NVENC: nvEncInitializeEncoder вернул {:?} с multiPass/TemporalAQ, повторяем без них",
                status
            );
            encode_config.rcParams.multiPass = NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
            encode_config.rcParams.set_enableTemporalAQ(0);
            init_params.encodeConfig = &mut encode_config;
            // SAFETY: Повторная инициализация сессии NVENC с отключенными multiPass и Temporal AQ.
            status = unsafe { init_fn(encoder_ptr, &mut init_params) };
        }
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                // SAFETY: Освобождаем открытую сессию NVENC при ошибке nvEncInitializeEncoder.
                unsafe {
                    let _ = destroy_fn(encoder_ptr);
                }
            }
            return Err(EncodeError::MediaTypeConfigFailed(format!(
                "Ошибка инициализации энкодера: {:?}",
                status
            )));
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
                    unsafe {
                        let _ = destroy_fn(encoder_ptr);
                    }
                }
                return Err(EncodeError::MediaTypeConfigFailed(
                    "nvEncCreateBitstreamBuffer отсутствует".into(),
                ));
            }
        };

        let status = unsafe { create_bs_fn(encoder_ptr, &mut create_bitstream) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            if let Some(destroy_fn) = fn_list.nvEncDestroyEncoder {
                // SAFETY: Освобождаем сессию NVENC при ошибке создания битового буфера.
                unsafe {
                    let _ = destroy_fn(encoder_ptr);
                }
            }
            return Err(EncodeError::MediaTypeConfigFailed(format!(
                "Ошибка создания битового буфера: {:?}",
                status
            )));
        }

        tracing::info!(
            "NVENC Аппаратный энкодер готов: {}x{} @ {} FPS, {} кбит/с, пресет: {:08x}, тюнинг: {:?}, TemporalAQ: {}",
            width,
            height,
            effective_fps,
            bitrate_kbps,
            selected_preset.Data1,
            selected_tuning,
            temporal_aq_supported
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
            _device_ref: device_ref,
            _lib: lib,
        })
    }

    /// Динамическое одновременное изменение битрейта и частоты кадров (FPS) на лету без перезапуска сессии кодировщика
    pub fn reconfigure(&mut self, new_bitrate_kbps: u32, new_fps: u32) -> Result<(), EncodeError> {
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

        // SAFETY: `self.encoder_ptr` — активная сессия NVENC, `reconfig_params` ссылается на валидный `candidate_config`.
        let status = unsafe { reconfig_fn(self.encoder_ptr, &mut reconfig_params) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::MediaTypeConfigFailed(format!(
                "Ошибка reconfigure({} kbps, {} fps): {:?}",
                new_bitrate_kbps, candidate_fps, status
            )));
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
            // SAFETY: `entry.handle` был зарегистрирован на `self.encoder_ptr`, а `entry._texture_ref`
            // удерживает COM-объект живым до окончания nvEncUnregisterResource.
            unsafe {
                if let Some(unreg_fn) = self.fn_list.nvEncUnregisterResource {
                    let _ = unreg_fn(self.encoder_ptr, entry.handle);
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
            // SAFETY: `entry.handle` был зарегистрирован на `self.encoder_ptr`, а `entry._texture_ref`
            // удерживает COM-объект живым до окончания nvEncUnregisterResource.
            unsafe {
                if let Some(unreg_fn) = self.fn_list.nvEncUnregisterResource {
                    let _ = unreg_fn(self.encoder_ptr, entry.handle);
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
    /// Если `texture_ptr` не равен null, он обязан указывать на живой COM-объект
    /// `ID3D11Texture2D`, созданный на том же `ID3D11Device` и валидный на время вызова.
    pub unsafe fn encode_frame_raw_into_ex(
        &mut self,
        texture_ptr: *mut c_void,
        force_keyframe: bool,
        cache_registration: bool,
        out_buf: &mut Vec<u8>,
    ) -> Result<(bool, u64), EncodeError> {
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
                } else {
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
            return Err(EncodeError::ProcessInputFailed(format!(
                "Ошибка маппинга ресурса: {:?}",
                status
            )));
        }

        let input_buffer = map_resource.mappedResource;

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
            if status == NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST {
                return Err(EncodeError::DeviceLost);
            }
            return Err(EncodeError::ProcessOutputFailed(format!(
                "Ошибка encode_picture: {:?}",
                status
            )));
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
                // SAFETY: Обязательно размапливаем input_buffer и освобождаем одноразовую регистрацию.
                unsafe {
                    if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                        let _ = unmap_fn(self.encoder_ptr, input_buffer);
                    }
                }
                cleanup_registration(self, registered_handle, false);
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
            cleanup_registration(self, registered_handle, false);
            return Err(EncodeError::ProcessOutputFailed(format!(
                "Ошибка lock_bitstream: {:?}",
                status
            )));
        }

        out_buf.clear();
        if lock_bitstream.bitstreamSizeInBytes > 0 && !lock_bitstream.bitstreamBufferPtr.is_null() {
            // SAFETY: `bitstreamBufferPtr` не равен null, `bitstreamSizeInBytes > 0`,
            // и память буфера остаётся валидной до вызова `nvEncUnlockBitstream`.
            let slice = unsafe {
                std::slice::from_raw_parts(
                    lock_bitstream.bitstreamBufferPtr as *const u8,
                    lock_bitstream.bitstreamSizeInBytes as usize,
                )
            };
            out_buf.extend_from_slice(slice);
        } else if lock_bitstream.bitstreamSizeInBytes > 0
            && lock_bitstream.bitstreamBufferPtr.is_null()
        {
            // SAFETY: Завершаем блокировку bitstream и размапливаем input_buffer перед возвратом ошибки.
            unsafe {
                if let Some(unlock_fn) = self.fn_list.nvEncUnlockBitstream {
                    let _ = unlock_fn(self.encoder_ptr, self.output_bitstream);
                }
                if let Some(unmap_fn) = self.fn_list.nvEncUnmapInputResource {
                    let _ = unmap_fn(self.encoder_ptr, input_buffer);
                }
            }
            cleanup_registration(self, registered_handle, false);
            return Err(EncodeError::ProcessOutputFailed(
                "NVENC lock_bitstream вернул null bitstreamBufferPtr при ненулевом размере".into(),
            ));
        }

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
            return Ok(register_resource.registeredResource);
        }

        // Если NVENC вернул ошибку (например, исчерпан лимит зарегистрированных ресурсов), сбрасываем кэш и повторяем
        self.clear_registered_resources();
        // SAFETY: Повторная регистрация на валидных `self.encoder_ptr` и `texture_ptr`.
        let retry_status = unsafe { reg_fn(self.encoder_ptr, &mut register_resource) };
        if retry_status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(EncodeError::ProcessInputFailed(format!(
                "Ошибка регистрации текстуры: {:?}",
                retry_status
            )));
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
}
