use std::sync::Arc;
use std::time::Instant;
use windows::core::{Error as WinError, Interface, HRESULT};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_NOINTERFACE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

pub const MAX_CURSOR_DIM: u16 = 128;
const MAX_POINTER_SHAPE_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedCursorShape {
    pub shape_id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    pub shape: Option<CapturedCursorShape>,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

pub type CursorUpdateCallback = Arc<dyn Fn(CursorUpdate) + Send + Sync>;

pub(crate) fn compute_cursor_shape_id(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: &[u8],
) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for slice in [
        &width.to_le_bytes()[..],
        &height.to_le_bytes()[..],
        &hotspot_x.to_le_bytes()[..],
        &hotspot_y.to_le_bytes()[..],
        rgba,
    ] {
        for &byte in slice {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

pub(crate) fn convert_pointer_shape(
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    raw: &[u8],
) -> Option<CapturedCursorShape> {
    let max_dim = u32::from(MAX_CURSOR_DIM);
    if info.Width == 0 || info.Width > max_dim || info.Height == 0 {
        return None;
    }
    let width = u16::try_from(info.Width).ok()?;
    let pitch = usize::try_from(info.Pitch).ok()?;

    let (height, rgba) = if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        if info.Height < 2 || !info.Height.is_multiple_of(2) {
            return None;
        }
        let cursor_height = info.Height / 2;
        if cursor_height > max_dim {
            return None;
        }
        let min_pitch = usize::try_from(info.Width.div_ceil(8)).ok()?;
        if pitch < min_pitch {
            return None;
        }
        let required = usize::try_from(info.Height).ok()?.checked_mul(pitch)?;
        if raw.len() < required {
            return None;
        }
        let h_usize = usize::try_from(cursor_height).ok()?;
        let w_usize = usize::from(width);
        let mut out = vec![0u8; w_usize.checked_mul(h_usize)?.checked_mul(4)?];
        for y in 0..h_usize {
            let and_row = &raw[y * pitch..(y + 1) * pitch];
            let xor_row = &raw[(y + h_usize) * pitch..(y + h_usize + 1) * pitch];
            let dst_row = &mut out[y * w_usize * 4..(y + 1) * w_usize * 4];
            for x in 0..w_usize {
                let mask = 0x80u8 >> (x & 7);
                let byte_idx = x >> 3;
                let and_bit = (and_row[byte_idx] & mask) != 0;
                let xor_bit = (xor_row[byte_idx] & mask) != 0;
                let pixel = match (and_bit, xor_bit) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0, 0, 0, 0],
                    (true, true) => [0, 0, 0, 255],
                };
                dst_row[x * 4..x * 4 + 4].copy_from_slice(&pixel);
            }
        }
        (u16::try_from(cursor_height).ok()?, out)
    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32
        || info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
    {
        if info.Height > max_dim {
            return None;
        }
        let min_pitch = usize::from(width).checked_mul(4)?;
        if pitch < min_pitch {
            return None;
        }
        let h_usize = usize::try_from(info.Height).ok()?;
        let required = h_usize.checked_mul(pitch)?;
        if raw.len() < required {
            return None;
        }
        let w_usize = usize::from(width);
        let masked = info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        let mut out = vec![0u8; w_usize.checked_mul(h_usize)?.checked_mul(4)?];
        for y in 0..h_usize {
            let src_row = &raw[y * pitch..(y + 1) * pitch];
            let dst_row = &mut out[y * w_usize * 4..(y + 1) * w_usize * 4];
            for x in 0..w_usize {
                let s = x * 4;
                let b = src_row[s];
                let g = src_row[s + 1];
                let r = src_row[s + 2];
                let a = src_row[s + 3];
                let pixel = if masked {
                    if a == 0 {
                        [r, g, b, 255]
                    } else if r == 0 && g == 0 && b == 0 {
                        [0, 0, 0, 0]
                    } else {
                        [255 - r, 255 - g, 255 - b, 255]
                    }
                } else {
                    [r, g, b, a]
                };
                dst_row[s..s + 4].copy_from_slice(&pixel);
            }
        }
        (u16::try_from(info.Height).ok()?, out)
    } else {
        return None;
    };

    let hotspot_x = info.HotSpot.x.clamp(0, i32::from(width - 1)) as u16;
    let hotspot_y = info.HotSpot.y.clamp(0, i32::from(height - 1)) as u16;
    let shape_id = compute_cursor_shape_id(width, height, hotspot_x, hotspot_y, &rgba);
    Some(CapturedCursorShape {
        shape_id,
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba,
    })
}

use crate::error::CaptureError;
use crate::rect_dimensions;

/// Информация о видеокарте
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub index: u32,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_video_memory: usize,
}

fn luid_matches(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

fn find_adapter_by_luid(luids: &[LUID], preferred_index: u32, target: LUID) -> Option<u32> {
    if let Some(desc_luid) = luids.get(preferred_index as usize) {
        if luid_matches(*desc_luid, target) {
            return Some(preferred_index);
        }
    }
    luids
        .iter()
        .position(|&candidate| luid_matches(candidate, target))
        .and_then(|idx| u32::try_from(idx).ok())
}

fn d3d11_creation_flag_candidates() -> [D3D11_CREATE_DEVICE_FLAG; 2] {
    [
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    ]
}

fn classify_dxgi_hresult(hr: HRESULT, err: WinError) -> CaptureError {
    if hr == DXGI_ERROR_ACCESS_LOST {
        CaptureError::AccessLost
    } else if hr == DXGI_ERROR_MODE_CHANGE_IN_PROGRESS {
        CaptureError::ModeChanged
    } else if hr == DXGI_ERROR_DEVICE_REMOVED
        || hr == DXGI_ERROR_DEVICE_RESET
        || hr == DXGI_ERROR_DEVICE_HUNG
        || hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR
    {
        CaptureError::DeviceLost { hresult: hr.0 }
    } else if hr == DXGI_ERROR_UNSUPPORTED {
        CaptureError::Unsupported { hresult: hr.0 }
    } else if hr == E_ACCESSDENIED {
        CaptureError::PermissionDenied { hresult: hr.0 }
    } else if hr == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE {
        CaptureError::NotCurrentlyAvailable { hresult: hr.0 }
    } else if hr == DXGI_ERROR_SESSION_DISCONNECTED {
        CaptureError::SessionDisconnected { hresult: hr.0 }
    } else {
        CaptureError::Windows(err)
    }
}

fn classify_dxgi_error(err: WinError) -> CaptureError {
    classify_dxgi_hresult(err.code(), err)
}

fn classify_acquire_error(err: WinError, timeout_ms: u32) -> CaptureError {
    let hr = err.code();
    if hr == DXGI_ERROR_WAIT_TIMEOUT {
        CaptureError::Timeout(timeout_ms)
    } else {
        classify_dxgi_hresult(hr, err)
    }
}

fn should_fallback_from_duplicate_output1(hr: HRESULT) -> bool {
    hr == E_NOINTERFACE || hr == DXGI_ERROR_UNSUPPORTED
}

/// Внутренний RAII-guard для вызова `IDXGIOutputDuplication::ReleaseFrame()`.
/// Объявляется последним полем в `AcquiredFrame`, гарантируя, что COM-ссылка `ID3D11Texture2D`
/// будет освобождена строго ДО вызова `ReleaseFrame()` согласно контракту DXGI Desktop Duplication.
struct ReleaseFrameGuard<'a>(&'a IDXGIOutputDuplication);

impl Drop for ReleaseFrameGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.0` валиден в течение `'a` и владеет захваченным кадром.
        // Все COM-ссылки на поверхность кадра внутри `AcquiredFrame` освобождаются до этого Drop.
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// RAII-обёртка над захваченным кадром.
/// При выходе из области видимости сначала освобождает COM-ссылку на текстуру,
/// а затем автоматически освобождает кадр в DXGI через `ReleaseFrame()`.
pub struct AcquiredFrame<'a> {
    texture: ID3D11Texture2D,
    pub info: DXGI_OUTDUPL_FRAME_INFO,
    pub acquired_at: Instant,
    _release_guard: ReleaseFrameGuard<'a>,
}

impl AcquiredFrame<'_> {
    /// Заимствование текстуры кадра строго на время жизни `AcquiredFrame`.
    /// Вызывающая сторона не должна клонировать COM-ссылку за пределы этой обёртки.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Reads and converts the updated DXGI pointer shape for the currently acquired frame.
    /// Returns `Ok(None)` when the frame carries no shape update or when the shape format or
    /// dimensions fall outside supported bounds.
    pub fn pointer_shape(
        &self,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<CapturedCursorShape>, CaptureError> {
        let required_hint = self.info.PointerShapeBufferSize;
        if required_hint == 0 {
            return Ok(None);
        }
        let hint_len = usize::try_from(required_hint)
            .ok()
            .filter(|&n| n <= MAX_POINTER_SHAPE_BUFFER_BYTES)
            .ok_or_else(|| {
                CaptureError::AcquireFailed("Pointer shape buffer size exceeds limit".into())
            })?;
        if scratch.len() < hint_len {
            scratch.resize(hint_len, 0);
        }

        let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required = 0u32;
        let buf_len = u32::try_from(scratch.len()).unwrap_or(u32::MAX);
        // SAFETY: `self._release_guard.0` owns the acquired frame for the lifetime of `self`.
        // `scratch` is valid and writable for `buf_len` bytes, and `required`/`shape_info`
        // refer to initialized local variables.
        let first = unsafe {
            self._release_guard.0.GetFramePointerShape(
                buf_len,
                scratch.as_mut_ptr().cast(),
                &mut required,
                &mut shape_info,
            )
        };
        if let Err(err) = first {
            if err.code() != DXGI_ERROR_MORE_DATA {
                return Err(classify_dxgi_error(err));
            }
            let retry_len = usize::try_from(required)
                .ok()
                .filter(|&n| n > 0 && n <= MAX_POINTER_SHAPE_BUFFER_BYTES)
                .ok_or_else(|| {
                    CaptureError::AcquireFailed("Pointer shape buffer size exceeds limit".into())
                })?;
            scratch.resize(retry_len, 0);
            required = 0;
            let retry_buf_len = u32::try_from(scratch.len()).unwrap_or(u32::MAX);
            // SAFETY: `self._release_guard.0` still owns the acquired frame and `scratch`
            // holds `retry_buf_len` writable bytes.
            unsafe {
                self._release_guard.0.GetFramePointerShape(
                    retry_buf_len,
                    scratch.as_mut_ptr().cast(),
                    &mut required,
                    &mut shape_info,
                )
            }
            .map_err(classify_dxgi_error)?;
        }

        let actual_len = usize::try_from(required).unwrap_or(0).min(scratch.len());
        Ok(convert_pointer_shape(&shape_info, &scratch[..actual_len]))
    }
}

pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    width: u32,
    height: u32,
    adapter_index: u32,
    output_index: u32,
    adapter_luid: LUID,
}

impl DxgiCapturer {
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn adapter_index(&self) -> u32 {
        self.adapter_index
    }

    pub fn output_index(&self) -> u32 {
        self.output_index
    }

    pub fn adapter_luid(&self) -> LUID {
        self.adapter_luid
    }

    fn create_d3d11_device(
        adapter: &IDXGIAdapter1,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut last_err = None;
        let mut created = None;

        for flags in d3d11_creation_flag_candidates() {
            let mut device_opt: Option<ID3D11Device> = None;
            let mut context_opt: Option<ID3D11DeviceContext> = None;
            // SAFETY: `adapter` is a valid IDXGIAdapter1 COM interface and output pointers
            // refer to local writable `Option` slots.
            let res = unsafe {
                D3D11CreateDevice(
                    adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    None,
                    Some(&mut context_opt),
                )
            };
            match res {
                Ok(()) => {
                    created = Some((device_opt, context_opt));
                    break;
                }
                Err(e) => {
                    if (flags.0 & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0) != 0 {
                        tracing::warn!(
                            error = %e,
                            "D3D11 device creation with video support failed, retrying without video flag"
                        );
                    }
                    last_err = Some(e);
                }
            }
        }

        let (device_opt, context_opt) = match created {
            Some(pair) => pair,
            None => {
                return Err(last_err.map(CaptureError::Windows).unwrap_or_else(|| {
                    CaptureError::InitializationFailed("D3D11 device creation failed".into())
                }));
            }
        };

        let device = device_opt.ok_or_else(|| {
            CaptureError::InitializationFailed("D3D11 device creation returned null".into())
        })?;
        let context = context_opt.ok_or_else(|| {
            CaptureError::InitializationFailed(
                "D3D11 immediate context creation returned null".into(),
            )
        })?;

        let multithread = context.cast::<ID3D11Multithread>()?;
        // SAFETY: The newly created immediate context has not yet been shared across threads.
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                return Err(CaptureError::InitializationFailed(
                    "unprotected DXGI context".into(),
                ));
            }
        }

        Ok((device, context))
    }

    fn duplicate_output(
        output: &IDXGIOutput,
        device: &ID3D11Device,
    ) -> Result<IDXGIOutputDuplication, CaptureError> {
        let supported_formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
        if let Ok(output5) = output.cast::<IDXGIOutput5>() {
            // SAFETY: `output5` and `device` belong to the same adapter and `supported_formats`
            // is a valid non-empty slice for the duration of the call.
            match unsafe { output5.DuplicateOutput1(device, 0, &supported_formats) } {
                Ok(duplication) => return Ok(duplication),
                Err(err) if should_fallback_from_duplicate_output1(err.code()) => {
                    tracing::debug!(
                        error = %err,
                        "DuplicateOutput1 unavailable on output, falling back to DuplicateOutput"
                    );
                }
                Err(err) => return Err(classify_dxgi_error(err)),
            }
        }

        let output1: IDXGIOutput1 = output.cast()?;
        // SAFETY: `output1` and `device` belong to the same adapter and are valid COM objects.
        unsafe { output1.DuplicateOutput(device) }.map_err(classify_dxgi_error)
    }

    fn resolve_adapter_by_luid(
        factory: &IDXGIFactory1,
        preferred_index: u32,
        target: LUID,
    ) -> Result<(u32, IDXGIAdapter1, LUID), CaptureError> {
        let mut adapters = Vec::new();
        let mut luids = Vec::new();
        let mut idx = 0u32;
        // SAFETY: `factory` is a valid IDXGIFactory1 COM object.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            // SAFETY: `adapter` is a valid IDXGIAdapter1 returned by `EnumAdapters1`.
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                luids.push(desc.AdapterLuid);
                adapters.push(adapter);
            } else {
                break;
            }
            idx += 1;
        }
        let found = find_adapter_by_luid(&luids, preferred_index, target)
            .ok_or(CaptureError::NoAdapterFound)?;
        let luid = luids[found as usize];
        let adapter = adapters.swap_remove(found as usize);
        Ok((found, adapter, luid))
    }

    /// Получить список всех доступных GPU-адаптеров
    pub fn enumerate_adapters() -> Result<Vec<AdapterInfo>, CaptureError> {
        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut list = Vec::new();
        let mut index = 0;

        // SAFETY: `factory` is valid for the duration of enumeration.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
            // SAFETY: `adapter` is a valid COM object returned by `EnumAdapters1`.
            let desc = unsafe { adapter.GetDesc1()? };

            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let description = String::from_utf16_lossy(&desc.Description[..len]);

            list.push(AdapterInfo {
                index,
                description,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_video_memory: desc.DedicatedVideoMemory,
            });
            index += 1;
        }

        Ok(list)
    }

    /// Инициализация захвата для указанного GPU и монитора с использованием переданной DXGI-фабрики.
    pub(crate) fn new_with_factory(
        factory: &IDXGIFactory1,
        adapter_index: u32,
        output_index: u32,
    ) -> Result<Self, CaptureError> {
        // SAFETY: `factory` is a valid IDXGIFactory1 COM object.
        let adapter: IDXGIAdapter1 = unsafe {
            factory
                .EnumAdapters1(adapter_index)
                .map_err(|_| CaptureError::NoAdapterFound)?
        };
        // SAFETY: `adapter` is a valid IDXGIAdapter1 COM object.
        let adapter_desc = unsafe { adapter.GetDesc1()? };
        let adapter_luid = adapter_desc.AdapterLuid;

        // SAFETY: `adapter` is valid for output enumeration.
        let output: IDXGIOutput = unsafe {
            adapter
                .EnumOutputs(output_index)
                .map_err(|_| CaptureError::OutputNotFound(output_index))?
        };

        // SAFETY: `output` is a valid IDXGIOutput COM object.
        let output_desc = unsafe { output.GetDesc()? };
        let (_, _, width, height) =
            rect_dimensions(output_desc.DesktopCoordinates).ok_or_else(|| {
                CaptureError::InitializationFailed("Invalid desktop output bounds".into())
            })?;

        let (device, context) = Self::create_d3d11_device(&adapter)?;
        let duplication = Self::duplicate_output(&output, &device)?;

        tracing::info!(
            "DXGI Capturer успешно создан: {}x{}, адаптер #{}, монитор #{}",
            width,
            height,
            adapter_index,
            output_index
        );

        Ok(Self {
            device,
            context,
            duplication: Some(duplication),
            width,
            height,
            adapter_index,
            output_index,
            adapter_luid,
        })
    }

    /// Инициализация захвата для указанного GPU (по умолчанию 0 или дискретная карта) и монитора (по умолчанию 0)
    pub fn new(adapter_index: u32, output_index: u32) -> Result<Self, CaptureError> {
        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        Self::new_with_factory(&factory, adapter_index, output_index)
    }

    /// Попытка пересоздать дубликатор при потере контекста (DXGI_ERROR_ACCESS_LOST / TDR).
    /// Предыдущее рабочее состояние (устройство, контекст, размеры, адаптер) сохраняется при ошибке
    /// инициализации нового адаптера, выхода или устройства.
    pub fn recreate(&mut self) -> Result<(), CaptureError> {
        tracing::warn!("Пересоздание DXGI Desktop Duplication...");

        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let (resolved_adapter_idx, adapter, resolved_luid) =
            Self::resolve_adapter_by_luid(&factory, self.adapter_index, self.adapter_luid)?;

        // SAFETY: `adapter` is a valid IDXGIAdapter1 matching `self.adapter_luid`.
        let output: IDXGIOutput = unsafe {
            adapter
                .EnumOutputs(self.output_index)
                .map_err(|_| CaptureError::OutputNotFound(self.output_index))?
        };
        // SAFETY: `output` is a valid IDXGIOutput COM object.
        let output_desc = unsafe { output.GetDesc()? };
        let (_, _, new_width, new_height) = rect_dimensions(output_desc.DesktopCoordinates)
            .ok_or_else(|| {
                CaptureError::InitializationFailed("Invalid desktop output bounds".into())
            })?;

        // Build replacement D3D11 device/context into locals before touching `self`.
        // SAFETY: `self.device` is a valid ID3D11Device COM object.
        let replacement_device = if let Err(reason) =
            unsafe { self.device.GetDeviceRemovedReason() }
        {
            tracing::warn!(
                "Обнаружен сброс D3D11 устройства (GetDeviceRemovedReason: {:?}), пересоздаём ID3D11Device/Context...",
                reason
            );
            Some(Self::create_d3d11_device(&adapter)?)
        } else {
            None
        };

        let candidate_device = replacement_device
            .as_ref()
            .map_or(&self.device, |(dev, _)| dev);

        // DXGI rejects duplicating the same output twice in one process while the previous
        // duplication handle is alive, so drop it immediately before calling DuplicateOutput.
        // Keep device/context/geometry fields untouched until duplication succeeds.
        let _old_duplication = self.duplication.take();
        let duplication = Self::duplicate_output(&output, candidate_device)?;

        if let Some((new_device, new_context)) = replacement_device {
            self.device = new_device;
            self.context = new_context;
        }
        self.adapter_index = resolved_adapter_idx;
        self.adapter_luid = resolved_luid;
        self.width = new_width;
        self.height = new_height;
        self.duplication = Some(duplication);

        tracing::info!(
            "DXGI Desktop Duplication успешно пересоздан ({}x{})",
            self.width,
            self.height
        );
        Ok(())
    }

    /// Захват следующего кадра с таймаутом. Эксклюзивная ссылка гарантирует отсутствие
    /// повторного `AcquireNextFrame` до освобождения предыдущего `AcquiredFrame`.
    pub fn acquire_frame(&mut self, timeout_ms: u32) -> Result<AcquiredFrame<'_>, CaptureError> {
        let duplication = self.duplication.as_ref().ok_or(CaptureError::AccessLost)?;
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource_opt: Option<IDXGIResource> = None;

        // SAFETY: `duplication` is a valid IDXGIOutputDuplication and both output pointers
        // refer to initialized local variables.
        let res =
            unsafe { duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt) };

        if let Err(e) = res {
            return Err(classify_acquire_error(e, timeout_ms));
        }

        // Guard is created immediately after AcquireNextFrame succeeds so ReleaseFrame() runs
        // on every early error path (null resource or QueryInterface failure).
        let release_guard = ReleaseFrameGuard(duplication);
        let texture: ID3D11Texture2D = {
            let resource = resource_opt.ok_or_else(|| {
                CaptureError::AcquireFailed("Desktop resource was null on acquire".into())
            })?;
            resource.cast()?
        };

        Ok(AcquiredFrame {
            texture,
            info: frame_info,
            acquired_at: Instant::now(),
            _release_guard: release_guard,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice;

    #[test]
    fn dxgi_error_classification_preserves_specific_hresults() {
        let make = |hr: HRESULT| WinError::from_hresult(hr);
        assert!(matches!(
            classify_acquire_error(make(DXGI_ERROR_WAIT_TIMEOUT), 20),
            CaptureError::Timeout(20)
        ));
        assert!(matches!(
            classify_dxgi_error(make(DXGI_ERROR_ACCESS_LOST)),
            CaptureError::AccessLost
        ));
        assert!(matches!(
            classify_dxgi_error(make(DXGI_ERROR_MODE_CHANGE_IN_PROGRESS)),
            CaptureError::ModeChanged
        ));
        for hr in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_DEVICE_HUNG,
            DXGI_ERROR_DRIVER_INTERNAL_ERROR,
        ] {
            assert!(matches!(
                classify_dxgi_error(make(hr)),
                CaptureError::DeviceLost { hresult } if hresult == hr.0
            ));
        }
        assert!(matches!(
            classify_dxgi_error(make(DXGI_ERROR_UNSUPPORTED)),
            CaptureError::Unsupported { hresult } if hresult == DXGI_ERROR_UNSUPPORTED.0
        ));
        assert!(matches!(
            classify_dxgi_error(make(E_ACCESSDENIED)),
            CaptureError::PermissionDenied { hresult } if hresult == E_ACCESSDENIED.0
        ));
        assert!(matches!(
            classify_dxgi_error(make(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE)),
            CaptureError::NotCurrentlyAvailable { hresult }
                if hresult == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE.0
        ));
        assert!(matches!(
            classify_dxgi_error(make(DXGI_ERROR_SESSION_DISCONNECTED)),
            CaptureError::SessionDisconnected { hresult }
                if hresult == DXGI_ERROR_SESSION_DISCONNECTED.0
        ));
    }

    #[test]
    fn duplicate_output1_fallback_matches_only_unsupported_and_no_interface() {
        assert!(should_fallback_from_duplicate_output1(E_NOINTERFACE));
        assert!(should_fallback_from_duplicate_output1(
            DXGI_ERROR_UNSUPPORTED
        ));
        assert!(!should_fallback_from_duplicate_output1(E_ACCESSDENIED));
        assert!(!should_fallback_from_duplicate_output1(
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        ));
        assert!(!should_fallback_from_duplicate_output1(
            DXGI_ERROR_SESSION_DISCONNECTED
        ));
    }

    #[test]
    fn find_adapter_by_luid_prefers_existing_index_and_handles_reordering() {
        let a = LUID {
            LowPart: 1,
            HighPart: 0,
        };
        let b = LUID {
            LowPart: 2,
            HighPart: 0,
        };
        let c = LUID {
            LowPart: 3,
            HighPart: 0,
        };
        assert_eq!(find_adapter_by_luid(&[a, b, c], 1, b), Some(1));
        assert_eq!(find_adapter_by_luid(&[b, a, c], 1, b), Some(0));
        assert_eq!(
            find_adapter_by_luid(
                &[a, c],
                0,
                LUID {
                    LowPart: 99,
                    HighPart: 0,
                }
            ),
            None
        );
    }

    #[test]
    fn d3d11_device_requests_video_support_first_and_falls_back_to_bgra() {
        let flags = d3d11_creation_flag_candidates();
        assert_eq!(
            flags[0],
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
        );
        assert_eq!(flags[1], D3D11_CREATE_DEVICE_BGRA_SUPPORT);

        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().expect("factory") };
        // SAFETY: `factory` is valid for index 0 adapter query.
        if let Ok(adapter) = unsafe { factory.EnumAdapters1(0) } {
            let (device, _context) =
                DxgiCapturer::create_d3d11_device(&adapter).expect("create d3d11 device");
            // Hardware adapters supporting D3D11 video expose ID3D11VideoDevice when requested.
            assert!(device.cast::<ID3D11VideoDevice>().is_ok());
        }
    }

    #[test]
    fn dxgi_recreate_keeps_metadata_when_adapter_luid_is_missing() {
        // SAFETY: `CreateDXGIFactory1` has no caller pointer preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().expect("factory") };
        // SAFETY: `factory` is valid for index 0 adapter query.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(0) }) else {
            return;
        };
        let Ok((device, context)) = DxgiCapturer::create_d3d11_device(&adapter) else {
            return;
        };
        let missing_luid = LUID {
            LowPart: u32::MAX,
            HighPart: i32::MAX,
        };
        let mut capturer = DxgiCapturer {
            device,
            context,
            duplication: None,
            width: 1280,
            height: 720,
            adapter_index: 0,
            output_index: 0,
            adapter_luid: missing_luid,
        };
        assert!(matches!(
            capturer.recreate(),
            Err(CaptureError::NoAdapterFound)
        ));
        assert_eq!(capturer.width(), 1280);
        assert_eq!(capturer.height(), 720);
        assert_eq!(capturer.adapter_index(), 0);
        assert!(luid_matches(capturer.adapter_luid(), missing_luid));
    }

    #[test]
    fn monochrome_pointer_shape_converts_and_xor_masks_to_rgba() {
        // 4x2 monochrome cursor => DXGI reports Height = 4 (2 rows AND + 2 rows XOR).
        // Row 0: (and=0,xor=0) black, (and=0,xor=1) white, (and=1,xor=0) transparent, (and=1,xor=1) inverted->black
        // Row 1: all transparent
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: 4,
            Height: 4,
            Pitch: 1,
            HotSpot: windows::Win32::Foundation::POINT { x: 2, y: 1 },
        };
        let raw = [
            0b0011_0000u8, // AND row 0: bits 0,0,1,1
            0b1111_0000u8, // AND row 1: all transparent
            0b0101_0000u8, // XOR row 0: bits 0,1,0,1
            0b0000_0000u8, // XOR row 1: all 0
        ];
        let shape = convert_pointer_shape(&info, &raw).expect("monochrome shape");
        assert_eq!(shape.width, 4);
        assert_eq!(shape.height, 2);
        assert_eq!(shape.hotspot_x, 2);
        assert_eq!(shape.hotspot_y, 1);
        assert_ne!(shape.shape_id, 0);
        assert_eq!(
            shape.rgba,
            vec![
                0, 0, 0, 255, // black
                255, 255, 255, 255, // white
                0, 0, 0, 0, // transparent
                0, 0, 0, 255, // inverted fallback -> black
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
    }

    #[test]
    fn color_and_masked_color_pointer_shapes_convert_with_pitch_padding() {
        let color_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            Width: 2,
            Height: 2,
            Pitch: 12, // 4 bytes trailing row padding
            HotSpot: windows::Win32::Foundation::POINT { x: -5, y: 99 },
        };
        let color_raw = [
            10, 20, 30, 40, // (0,0) BGRA -> RGBA (30,20,10,40)
            50, 60, 70, 255, // (1,0)
            0xEE, 0xEE, 0xEE, 0xEE, // padding
            1, 2, 3, 0, // (0,1)
            4, 5, 6, 128, // (1,1)
            0xEE, 0xEE, 0xEE, 0xEE, // padding
        ];
        let color = convert_pointer_shape(&color_info, &color_raw).expect("color shape");
        assert_eq!(color.hotspot_x, 0);
        assert_eq!(color.hotspot_y, 1);
        assert_eq!(
            color.rgba,
            vec![
                30, 20, 10, 40, 70, 60, 50, 255, // row 0
                3, 2, 1, 0, 6, 5, 4, 128, // row 1
            ]
        );

        let masked_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            Width: 3,
            Height: 1,
            Pitch: 12,
            HotSpot: windows::Win32::Foundation::POINT { x: 1, y: 0 },
        };
        let masked_raw = [
            10, 20, 30, 0x00, // replace -> opaque (30,20,10,255)
            0, 0, 0, 0xFF, // XOR 0 -> transparent
            0xFF, 0xFF, 0xFF, 0xFF, // XOR white -> black (0,0,0,255)
        ];
        let masked = convert_pointer_shape(&masked_info, &masked_raw).expect("masked shape");
        assert_eq!(
            masked.rgba,
            vec![
                30, 20, 10, 255, // replace
                0, 0, 0, 0, // transparent
                0, 0, 0, 255, // inverted
            ]
        );
    }

    #[test]
    fn pointer_shape_rejects_invalid_bounds_and_hashes_deterministically() {
        let base_color = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            Width: 1,
            Height: 1,
            Pitch: 4,
            HotSpot: windows::Win32::Foundation::POINT { x: 0, y: 0 },
        };
        assert!(convert_pointer_shape(&base_color, &[1, 2, 3]).is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: 99,
                ..base_color
            },
            &[1, 2, 3, 255]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Width: 0,
                ..base_color
            },
            &[]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Width: u32::from(MAX_CURSOR_DIM) + 1,
                Pitch: (u32::from(MAX_CURSOR_DIM) + 1) * 4,
                ..base_color
            },
            &vec![0; (usize::from(MAX_CURSOR_DIM) + 1) * 4]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Height: u32::from(MAX_CURSOR_DIM) + 1,
                ..base_color
            },
            &vec![0; (usize::from(MAX_CURSOR_DIM) + 1) * 4]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
                Width: 1,
                Height: 3, // odd height invalid for monochrome
                Pitch: 1,
                HotSpot: windows::Win32::Foundation::POINT { x: 0, y: 0 },
            },
            &[0; 3]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
                Width: 1,
                Height: u32::from(MAX_CURSOR_DIM) * 2 + 2,
                Pitch: 1,
                HotSpot: windows::Win32::Foundation::POINT { x: 0, y: 0 },
            },
            &vec![0; usize::from(MAX_CURSOR_DIM) * 2 + 2]
        )
        .is_none());
        assert!(convert_pointer_shape(
            &DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Pitch: 2,
                ..base_color
            },
            &[0; 4]
        )
        .is_none());

        let max_mono_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            Width: u32::from(MAX_CURSOR_DIM),
            Height: u32::from(MAX_CURSOR_DIM) * 2,
            Pitch: u32::from(MAX_CURSOR_DIM) / 8,
            HotSpot: windows::Win32::Foundation::POINT { x: 10, y: 20 },
        };
        let max_mono_raw =
            vec![0u8; usize::from(MAX_CURSOR_DIM) * 2 * (usize::from(MAX_CURSOR_DIM) / 8)];
        let max_mono = convert_pointer_shape(&max_mono_info, &max_mono_raw).expect("128x128 mono");
        assert_eq!(max_mono.width, MAX_CURSOR_DIM);
        assert_eq!(max_mono.height, MAX_CURSOR_DIM);
        assert_eq!(
            max_mono.rgba.len(),
            usize::from(MAX_CURSOR_DIM) * usize::from(MAX_CURSOR_DIM) * 4
        );

        let a = convert_pointer_shape(&base_color, &[10, 20, 30, 255]).unwrap();
        let b = convert_pointer_shape(&base_color, &[10, 20, 30, 255]).unwrap();
        let c = convert_pointer_shape(&base_color, &[11, 20, 30, 255]).unwrap();
        assert_eq!(a.shape_id, b.shape_id);
        assert_ne!(a.shape_id, 0);
        assert_ne!(a.shape_id, c.shape_id);
        let id_hot0 = compute_cursor_shape_id(2, 2, 0, 0, &[0; 16]);
        let id_hot1 = compute_cursor_shape_id(2, 2, 1, 0, &[0; 16]);
        assert_ne!(id_hot0, id_hot1);
    }
}
