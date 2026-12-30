#[cfg(test)]
mod hevc_roundtrip;
mod probe;
use core_protocol::VideoCodec;
use probe::Delivery;
pub(crate) use probe::{rank_routes, DecoderProbe};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use windows::core::{AgileReference, Interface, GUID, VARIANT};
use windows::Win32::Foundation::{S_FALSE, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFShutdown, IMFTransform, MFCreateAlignedMemoryBuffer, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown,
    MFStartup, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_INPUT_STREAM_DOES_NOT_ADDREF, MFT_INPUT_STREAM_INFO,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE,
    MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use windows::Win32::Media::MediaFoundation::{CLSID_MSH264DecoderMFT, CLSID_MSH265DecoderMFT};

#[derive(Error, Debug)]
pub enum DecodeError {
    #[error("Ошибка Windows API: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("Кодек {0:?} не поддерживается на данном клиенте")]
    UnsupportedCodec(VideoCodec),
    #[error("Ошибка обработки входного буфера: {0}")]
    ProcessInputFailed(String),
    #[error("Ошибка обработки выходного кадра: {0}")]
    ProcessOutputFailed(String),
}

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub latency_us: u64,
}

/// Keep the allocator's sample and Media Foundation runtime alive until the
/// renderer has finished copying the leased surface.
pub struct SurfaceLease {
    // Field drop order matters: release the sample before calling MFShutdown.
    _sample: AgileReference<IMFSample>,
    _mf_lifetime: Arc<MfStartupGuard>,
}

pub enum DecodedFrameOutput {
    Gpu {
        texture: ID3D11Texture2D,
        subresource: u32,
        lease: SurfaceLease,
        crop: (u32, u32),
        width: u32,
        height: u32,
        decode_time_us: u64,
    },
    Cpu {
        width: u32,
        height: u32,
        decode_time_us: u64,
    },
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<DecodedFrameOutput>();
};

struct InputSampleSlot {
    sample: IMFSample,
    buffer: IMFMediaBuffer,
    capacity: u32,
}

/// Converts a stream `cbAlignment` boundary (power of 2, or 0/1 for none)
/// into the `alignment - 1` mask expected by `MFCreateAlignedMemoryBuffer`.
fn alignment_mask(cb_alignment: u32) -> Option<u32> {
    if cb_alignment <= 1 {
        None
    } else if cb_alignment.is_power_of_two() {
        Some(cb_alignment - 1)
    } else {
        cb_alignment.checked_next_power_of_two().map(|p| p - 1)
    }
}

fn create_media_buffer(
    capacity: u32,
    cb_alignment: u32,
) -> Result<IMFMediaBuffer, windows::core::Error> {
    // SAFETY: Caller holds an active Media Foundation startup guard.
    unsafe {
        if let Some(mask) = alignment_mask(cb_alignment) {
            MFCreateAlignedMemoryBuffer(capacity, mask)
        } else {
            MFCreateMemoryBuffer(capacity)
        }
    }
}

fn sample_duration_100ns(fps: u32) -> i64 {
    10_000_000i64 / i64::from(fps.max(1))
}

fn advance_sample_time(next_time_100ns: &mut i64, fps: u32) -> (i64, i64) {
    let duration = sample_duration_100ns(fps);
    let current = *next_time_100ns;
    *next_time_100ns = current.saturating_add(duration);
    (current, duration)
}

const MAX_STREAM_CHANGES: usize = 4;
const MAX_DRAIN_FRAMES: usize = 8;
const MAX_INPUT_RETRIES: usize = 3;

fn drain_with<T, E>(
    max_frames: usize,
    mut pull: impl FnMut() -> Result<Option<T>, E>,
) -> Result<(Option<T>, usize), E> {
    let mut latest = None;
    let mut count = 0usize;
    for _ in 0..max_frames {
        match pull()? {
            Some(frame) => {
                latest = Some(frame);
                count += 1;
            }
            None => break,
        }
    }
    Ok((latest, count))
}

impl InputSampleSlot {
    fn new(capacity: u32, alignment: u32) -> Result<Self, windows::core::Error> {
        // SAFETY: MF is active on this thread. The sample holds a reference to its buffer.
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = create_media_buffer(capacity, alignment)?;
            sample.AddBuffer(&buffer)?;
            Ok(Self {
                sample,
                buffer,
                capacity,
            })
        }
    }
}

/// RAII-обертка для `IMFMediaBuffer::Lock` / `Unlock`, гарантирующая разблокировку на любом пути выхода.
struct MediaBufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    max_len: u32,
    cur_len: u32,
}

impl<'a> MediaBufferLock<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self, windows::core::Error> {
        let mut ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        // SAFETY: `buffer` — валидный IMFMediaBuffer; при Ok указатель `ptr` валиден до Unlock().
        unsafe {
            buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))?;
        }
        Ok(Self {
            buffer,
            ptr,
            max_len,
            cur_len,
        })
    }

    fn unlock(self) -> Result<(), windows::core::Error> {
        let buffer = self.buffer;
        std::mem::forget(self);
        // SAFETY: `buffer` был заблокирован в `Self::lock` и еще не разблокирован.
        unsafe { buffer.Unlock() }
    }
}

impl Drop for MediaBufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: Гарантированный Unlock() при раннем возврате или ошибке.
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}

/// RAII-обертка над `CoInitializeEx` / `CoUninitialize`: освобождает COM в `Drop`
/// только если именно этот экземпляр инкрементировал счетчик (`S_OK` или `S_FALSE`).
struct ComInitGuard {
    initialized: bool,
    init_thread: std::thread::ThreadId,
}

impl ComInitGuard {
    fn init_mta() -> Self {
        // SAFETY: CoInitializeEx(None, COINIT_MULTITHREADED) безопасен для текущего потока;
        // CoUninitialize вызывается в Drop строго при S_OK/S_FALSE на том же потоке.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let initialized = hr == S_OK || hr == S_FALSE;
        Self {
            initialized,
            init_thread: std::thread::current().id(),
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.initialized && std::thread::current().id() == self.init_thread {
            // SAFETY: Текущий поток успешно вызвал CoInitializeEx (S_OK/S_FALSE) в init_mta().
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII-обертка над `MFStartup` / `MFShutdown`, гарантирующая парный `MFShutdown` на любых путях выхода.
struct MfStartupGuard {
    active: bool,
}

impl MfStartupGuard {
    fn startup() -> Result<Self, windows::core::Error> {
        // SAFETY: MFStartup парно балансируется вызовом MFShutdown в Drop.
        unsafe {
            MFStartup(MF_VERSION, 0)?;
        }
        Ok(Self { active: true })
    }
}

impl Drop for MfStartupGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Вызывается после освобождения всех Media Foundation COM-интерфейсов.
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

/// Параметры закодированного NV12-буфера и видимой области отображения (`MF_MT_MINIMUM_DISPLAY_APERTURE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nv12OutputLayout {
    coded_width: u32,
    coded_height: u32,
    stride: u32,
    visible_width: u32,
    visible_height: u32,
    crop_x: u32,
    crop_y: u32,
}

impl Nv12OutputLayout {
    fn from_dimensions(width: u32, height: u32) -> Self {
        Self {
            coded_width: width,
            coded_height: height,
            stride: width,
            visible_width: width,
            visible_height: height,
            crop_x: 0,
            crop_y: 0,
        }
    }

    fn apply_aperture(&mut self, offset_x: i16, offset_y: i16, width: i32, height: i32) {
        if offset_x < 0 || offset_y < 0 || width <= 0 || height <= 0 {
            return;
        }
        // Для NV12 (4:2:0) смещение кропа должно лежать на границе 2x2.
        let crop_x = (offset_x as u32) & !1;
        let crop_y = (offset_y as u32) & !1;
        let vis_w = width as u32;
        let vis_h = height as u32;
        if crop_x
            .checked_add(vis_w)
            .is_some_and(|right| right <= self.coded_width)
            && crop_y
                .checked_add(vis_h)
                .is_some_and(|bottom| bottom <= self.coded_height)
        {
            self.crop_x = crop_x;
            self.crop_y = crop_y;
            self.visible_width = vis_w;
            self.visible_height = vis_h;
        }
    }
}

fn read_display_aperture(media_type: &IMFMediaType) -> Option<MFVideoArea> {
    let mut raw = [0u8; std::mem::size_of::<MFVideoArea>()];
    let mut blob_size = 0u32;
    // SAFETY: `media_type` — валидный IMFMediaType; `raw` вмещает ровно size_of::<MFVideoArea>() байт.
    let res = unsafe {
        media_type.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            &mut raw,
            Some(&mut blob_size),
        )
    };
    if res.is_ok() && blob_size as usize == std::mem::size_of::<MFVideoArea>() {
        // SAFETY: `raw` полностью инициализирован вызовом GetBlob; read_unaligned безопасен при любом выравнивании.
        Some(unsafe { std::ptr::read_unaligned(raw.as_ptr() as *const MFVideoArea) })
    } else {
        None
    }
}

/// Упаковывает NV12-кадр из буфера со stride и coded-размерами в плотный NV12-буфер видимого размера.
fn copy_nv12_cropped(
    slice: &[u8],
    layout: Nv12OutputLayout,
    out_buf: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    let coded_w = layout.coded_width as usize;
    let coded_h = layout.coded_height as usize;
    let vis_w = layout.visible_width as usize;
    let vis_h = layout.visible_height as usize;
    let crop_x = (layout.crop_x as usize) & !1;
    let crop_y = (layout.crop_y as usize) & !1;
    let stride = (layout.stride as usize).max(coded_w);

    if coded_w == 0
        || coded_h == 0
        || vis_w == 0
        || vis_h == 0
        || crop_x.saturating_add(vis_w) > coded_w
        || crop_y.saturating_add(vis_h) > coded_h
    {
        return Err(DecodeError::ProcessOutputFailed(format!(
            "Некорректная геометрия NV12: visible={}x{}, crop=({},{}), coded={}x{}, stride={}",
            vis_w, vis_h, crop_x, crop_y, coded_w, coded_h, stride
        )));
    }

    let uv_base = stride.saturating_mul(coded_h);
    let min_strided = uv_base.saturating_add(stride.saturating_mul(coded_h / 2));
    if slice.len() < min_strided {
        return Err(DecodeError::ProcessOutputFailed(format!(
            "Недостаточный размер выходного NV12 буфера: {} < {} (coded={}x{}, stride={})",
            slice.len(),
            min_strided,
            coded_w,
            coded_h,
            stride
        )));
    }

    let vis_uv_h = vis_h / 2;
    let tight_size = vis_w
        .saturating_mul(vis_h)
        .saturating_add(vis_w.saturating_mul(vis_uv_h));

    out_buf.clear();
    out_buf.reserve(tight_size);

    if stride == vis_w && crop_x == 0 {
        let y_start = crop_y * stride;
        let y_len = vis_h * vis_w;
        out_buf.extend_from_slice(&slice[y_start..y_start + y_len]);

        let uv_start = uv_base + (crop_y / 2) * stride;
        let uv_len = vis_uv_h * vis_w;
        out_buf.extend_from_slice(&slice[uv_start..uv_start + uv_len]);
    } else {
        for row in 0..vis_h {
            let start = (crop_y + row) * stride + crop_x;
            out_buf.extend_from_slice(&slice[start..start + vis_w]);
        }
        let uv_crop_y = crop_y / 2;
        for row in 0..vis_uv_h {
            let start = uv_base + (uv_crop_y + row) * stride + crop_x;
            out_buf.extend_from_slice(&slice[start..start + vis_w]);
        }
    }

    Ok(())
}

/// Аппаратный декодер видеокадров на базе Windows Media Foundation MFT (Intel QuickSync / Direct3D)
pub struct MftVideoDecoder {
    decoder: Option<IMFTransform>,
    d3d_manager: Option<IMFDXGIDeviceManager>,
    dxva_enabled: bool,
    shared_device: bool,
    layout: Nv12OutputLayout,
    fps: u32,
    codec: VideoCodec,
    output_stream_id: u32,
    frame_count: u64,
    next_sample_time_100ns: i64,
    input_slot: Option<InputSampleSlot>,
    input_info: MFT_INPUT_STREAM_INFO,
    reusable_out_sample: Option<IMFSample>,
    reusable_out_buffer: Option<IMFMediaBuffer>,
    reusable_out_cap: u32,
    // Порядок полей важен: guard-ы стоят последними и срабатывают ПОСЛЕ освобождения COM/MFT полей.
    _mf_lifetime: Arc<MfStartupGuard>,
    _com_guard: ComInitGuard,
}

pub(crate) fn enable_multithread_protection_ctx(context: &ID3D11DeviceContext) -> bool {
    let Ok(mt) = context.cast::<ID3D11Multithread>() else {
        tracing::warn!("ID3D11DeviceContext не предоставляет ID3D11Multithread");
        return false;
    };
    // SAFETY: `mt` is a live COM interface queried from the D3D11 immediate context.
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
        mt.GetMultithreadProtected().as_bool()
    }
}

pub(crate) fn enable_multithread_protection(device: &ID3D11Device) -> bool {
    // SAFETY: `device` is a live ID3D11Device returning its immediate context.
    let Ok(context) = (unsafe { device.GetImmediateContext() }) else {
        return false;
    };
    enable_multithread_protection_ctx(&context)
}

pub(crate) fn is_multithread_protected(device: &ID3D11Device) -> bool {
    // SAFETY: `device` is a live ID3D11Device returning its immediate context.
    let Ok(context) = (unsafe { device.GetImmediateContext() }) else {
        return false;
    };
    let Ok(mt) = context.cast::<ID3D11Multithread>() else {
        return false;
    };
    // SAFETY: `mt` is a live COM interface queried from the immediate context.
    unsafe { mt.GetMultithreadProtected().as_bool() }
}

pub(crate) fn create_video_d3d11_device_on_adapter(
    reference_device: &ID3D11Device,
) -> Result<ID3D11Device, windows::core::Error> {
    let dxgi_device = reference_device.cast::<IDXGIDevice>()?;
    // SAFETY: `dxgi_device` is a valid interface on the live renderer device.
    let adapter = unsafe { dxgi_device.GetAdapter()? };
    create_d3d11_video_device(Some(&adapter))
}

fn create_d3d11_video_device(
    adapter: Option<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
) -> Result<ID3D11Device, windows::core::Error> {
    let driver_type = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let mut device = None;
    let mut context = None;
    // SAFETY: Creates a private D3D11 device with VIDEO_SUPPORT for MFT decode or probing.
    // D3D_DRIVER_TYPE_UNKNOWN is required whenever an explicit adapter is supplied.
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
    if video_res.is_err() {
        device = None;
        context = None;
        // SAFETY: Fallback hardware D3D11 device creation without VIDEO_SUPPORT.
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
    let dev = device.ok_or(windows::Win32::Foundation::E_POINTER)?;
    if let Some(ref ctx) = context {
        if !enable_multithread_protection_ctx(ctx) {
            tracing::warn!("Не удалось подтвердить многопоточную защиту D3D11 контекста декодера");
        }
    } else {
        let _ = enable_multithread_protection(&dev);
    }
    Ok(dev)
}

pub(crate) fn create_video_d3d11_device() -> Result<ID3D11Device, windows::core::Error> {
    create_d3d11_video_device(None)
}

fn read_nv12_stride(media_type: &IMFMediaType, coded_width: u32) -> Result<u32, DecodeError> {
    // SAFETY: `media_type` is a valid IMFMediaType.
    match unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
        Ok(raw) => {
            let signed = raw as i32;
            if signed < 0 {
                return Err(DecodeError::ProcessOutputFailed(format!(
                    "Отрицательный шаг строк NV12 не поддерживается: {signed}"
                )));
            }
            Ok((signed as u32).max(coded_width))
        }
        Err(_) => Ok(coded_width),
    }
}

fn refresh_layout_from_media_type(
    media_type: &IMFMediaType,
    layout: &mut Nv12OutputLayout,
    reset_aperture: bool,
) -> Result<bool, DecodeError> {
    let mut size_changed = false;
    // SAFETY: `media_type` is a valid IMFMediaType.
    if let Ok(new_size) = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
        let w = (new_size >> 32) as u32;
        let h = (new_size & 0xFFFF_FFFF) as u32;
        if w > 0 && h > 0 && (w != layout.coded_width || h != layout.coded_height) {
            layout.coded_width = w;
            layout.coded_height = h;
            size_changed = true;
        }
    }
    layout.stride = read_nv12_stride(media_type, layout.coded_width)?;
    if reset_aperture || size_changed {
        layout.visible_width = layout.coded_width;
        layout.visible_height = layout.coded_height;
        layout.crop_x = 0;
        layout.crop_y = 0;
    }
    if let Some(area) = read_display_aperture(media_type) {
        layout.apply_aperture(
            area.OffsetX.value,
            area.OffsetY.value,
            area.Area.cx,
            area.Area.cy,
        );
        return Ok(true);
    }
    Ok(false)
}

/// Выбирает нативный выходной тип NV12 из доступных типов самого MFT (сохраняет stride, размер сэмпла и display aperture)
fn configure_nv12_output_type(
    decoder: &IMFTransform,
    stream_id: u32,
    layout: &mut Nv12OutputLayout,
) -> Result<(), DecodeError> {
    let mut rejected_negative_stride = false;
    for idx in 0..32u32 {
        // SAFETY: decoder — валидный инициализированный IMFTransform с установленным input type.
        let avail_res = unsafe { decoder.GetOutputAvailableType(stream_id, idx) };
        let avail_type = match avail_res {
            Ok(t) => t,
            Err(_) => break,
        };

        // SAFETY: `avail_type` is a valid IMFMediaType returned by GetOutputAvailableType.
        let subtype = unsafe { avail_type.GetGUID(&MF_MT_SUBTYPE) };
        if subtype == Ok(MFVideoFormat_NV12) {
            let mut candidate = *layout;
            if refresh_layout_from_media_type(&avail_type, &mut candidate, true).is_err() {
                rejected_negative_stride = true;
                continue;
            }

            // SAFETY: `avail_type` получен от самого декодера и имеет subtype NV12.
            unsafe {
                decoder.SetOutputType(stream_id, &avail_type, 0)?;
            }

            // Некоторые драйверы выставляют размеры, stride или display aperture уже после SetOutputType.
            // SAFETY: stream_id настроен через SetOutputType выше.
            if let Ok(cur_type) = unsafe { decoder.GetOutputCurrentType(stream_id) } {
                refresh_layout_from_media_type(&cur_type, &mut candidate, false)?;
            }
            *layout = candidate;
            return Ok(());
        }
    }

    if rejected_negative_stride {
        return Err(DecodeError::ProcessOutputFailed(
            "MFT предложил только NV12 с отрицательным шагом строк".into(),
        ));
    }

    // Резервный вариант, если MFT не перечислил NV12 явно
    // SAFETY: Создаём стандартный тип вывода NV12 с заданным размером кадра.
    unsafe {
        let output_type: IMFMediaType = MFCreateMediaType()?;
        let frame_size = ((layout.coded_width as u64) << 32) | (layout.coded_height as u64);
        output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        output_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        decoder.SetOutputType(stream_id, &output_type, 0)?;
    }
    let mut candidate = Nv12OutputLayout::from_dimensions(layout.coded_width, layout.coded_height);
    // SAFETY: stream_id was configured via SetOutputType above.
    if let Ok(cur_type) = unsafe { decoder.GetOutputCurrentType(stream_id) } {
        refresh_layout_from_media_type(&cur_type, &mut candidate, true)?;
    }
    *layout = candidate;
    Ok(())
}

fn activate_decoder(codec: VideoCodec) -> Result<IMFTransform, DecodeError> {
    use windows::Win32::Media::MediaFoundation::{
        MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
    };
    let (clsid, subtype) = match codec {
        VideoCodec::H264 => (CLSID_MSH264DecoderMFT, MFVideoFormat_H264),
        VideoCodec::HEVC => (CLSID_MSH265DecoderMFT, MFVideoFormat_HEVC),
    };
    // SAFETY: Both callers hold COM and Media Foundation startup guards.
    if let Ok(transform) = unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) } {
        return Ok(transform);
    }
    // Store codecs can be discoverable through MF without a creatable COM class.
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: MF allocates count activation references in a CoTaskMem array.
    // Take and release every reference before freeing the backing array.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Err(DecodeError::UnsupportedCodec(codec));
        }
        let mut selected = None;
        for entry in std::slice::from_raw_parts_mut(list, count as usize) {
            if let Some(activation) = entry.take() {
                if selected.is_none() {
                    if let Ok(decoder) = activation.ActivateObject::<IMFTransform>() {
                        let _ = activation.DetachObject();
                        selected = Some(decoder);
                    }
                }
            }
        }
        windows::Win32::System::Com::CoTaskMemFree(Some(list.cast()));
        selected.ok_or(DecodeError::UnsupportedCodec(codec))
    }
}

impl MftVideoDecoder {
    #[inline]
    fn decoder(&self) -> &IMFTransform {
        self.decoder
            .as_ref()
            .expect("MftVideoDecoder: decoder is None")
    }
    /// Checks output delivery without a caller-supplied renderer device.
    pub fn is_codec_supported(codec: VideoCodec) -> bool {
        std::thread::spawn(move || {
            matches!(
                Self::trial_decode(codec, None),
                Ok(Some((Delivery::CpuUpload, _)))
            )
        })
        .join()
        .unwrap_or(false)
    }

    /// Eight 320x240 limited-range frames alternating black and white, with
    /// repeated parameter sets and an IDR every four frames. Each AU starts with AUD.
    fn trial_decode(
        codec: VideoCodec,
        device: Option<ID3D11Device>,
    ) -> Result<Option<(Delivery, u64)>, DecodeError> {
        if let Some(ref dev) = device {
            if !enable_multithread_protection(dev) {
                return Ok(None);
            }
        }
        let (stream, aud): (&[u8], u8) = match codec {
            VideoCodec::H264 => (include_bytes!("fixtures/levels.h264"), 9),
            VideoCodec::HEVC => (include_bytes!("fixtures/levels.hevc"), 70),
        };
        let mut dec = Self::new_with_device(320, 240, codec, device.clone())?;
        let mut bytes = Vec::new();
        let mut timings = Vec::with_capacity(8);
        let mut delivery = None;
        let mut previous = None;
        let mut transitions = 0;
        let mut start = 0;
        for end in stream
            .windows(5)
            .enumerate()
            .filter_map(|(i, b)| (i > 0 && b == [0, 0, 0, 1, aud]).then_some(i))
            .chain(std::iter::once(stream.len()))
        {
            let before = Instant::now();
            let output = dec.decode_into_output(&stream[start..end], &mut bytes)?;
            let elapsed = before.elapsed().as_micros() as u64;
            start = end;
            let (path, y) = match output {
                Some(DecodedFrameOutput::Gpu {
                    width: 320,
                    height: 240,
                    texture,
                    subresource,
                    crop,
                    lease: _lease,
                    ..
                }) => {
                    let Some(device) = device.as_ref() else {
                        return Ok(None);
                    };
                    (
                        Delivery::RenderTexture,
                        probe::texture_level(device, &texture, subresource, crop)?,
                    )
                }
                Some(DecodedFrameOutput::Cpu {
                    width: 320,
                    height: 240,
                    ..
                }) if bytes.len() == 320 * 240 * 3 / 2 => {
                    let Some(level) = probe::uniform_luma_level(&bytes, 320, 320, 240) else {
                        return Ok(None);
                    };
                    (Delivery::CpuUpload, level)
                }
                Some(_) => return Ok(None),
                None => continue,
            };
            if delivery.replace(path).is_some_and(|prior| prior != path) || (40..=210).contains(&y)
            {
                return Ok(None);
            }
            let white = y > 210;
            if previous.replace(white) == Some(!white) {
                transitions += 1;
            }
            timings.push(elapsed);
        }
        if timings.len() < 5 || transitions < 3 {
            return Ok(None);
        }
        let warm = &mut timings[1..];
        warm.sort_unstable();
        let sample_us = warm[warm.len() / 2];
        tracing::debug!(
            ?codec,
            ?delivery,
            transitions,
            sample_us,
            "MFT sample output"
        );
        Ok(delivery.map(|path| (path, sample_us)))
    }

    pub fn supported_codecs() -> Vec<VideoCodec> {
        let mut list = Vec::new();
        // Приоритет HEVC (если установлен кодек)
        if Self::is_codec_supported(VideoCodec::HEVC) {
            list.push(VideoCodec::HEVC);
        }
        if Self::is_codec_supported(VideoCodec::H264) {
            list.push(VideoCodec::H264);
        }
        list
    }

    pub fn new(width: u32, height: u32, codec: VideoCodec) -> Result<Self, DecodeError> {
        Self::new_with_device(width, height, codec, None)
    }

    pub fn new_with_device(
        width: u32,
        height: u32,
        codec: VideoCodec,
        d3d11_device: Option<ID3D11Device>,
    ) -> Result<Self, DecodeError> {
        let com_guard = ComInitGuard::init_mta();
        let mf_lifetime = Arc::new(MfStartupGuard::startup()?);

        let decoder = activate_decoder(codec)?;

        let mut shared_device = d3d11_device.is_some();
        let active_device = match d3d11_device {
            Some(dev) => {
                if enable_multithread_protection(&dev) {
                    Some(dev)
                } else {
                    tracing::warn!(
                        "Переданное D3D11-устройство не подтвердило защиту контекста; DXVA zero-copy отключен"
                    );
                    shared_device = false;
                    None
                }
            }
            None => create_video_d3d11_device().ok(),
        };

        let mut d3d_manager: Option<IMFDXGIDeviceManager> = None;
        let mut dxva_enabled = false;
        if let Some(ref dev) = active_device {
            let mut reset_token = 0u32;
            let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: MFCreateDXGIDeviceManager вызывается после MFStartup; при успехе
            // привязываем D3D11-устройство и передаём менеджер в MFT до настройки медиатипов.
            let mgr_res = unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt) };
            match mgr_res {
                Ok(()) => {
                    if let Some(manager) = manager_opt {
                        // SAFETY: `manager` and `dev` are valid COM objects and MF is active.
                        let setup_res = unsafe {
                            manager.ResetDevice(dev, reset_token).and_then(|()| {
                                decoder.ProcessMessage(
                                    MFT_MESSAGE_SET_D3D_MANAGER,
                                    manager.as_raw() as usize,
                                )
                            })
                        };
                        match setup_res {
                            Ok(()) => {
                                dxva_enabled = true;
                                d3d_manager = Some(manager);
                                tracing::info!(
                                    "MFT D3D11VA (IMFDXGIDeviceManager) активирован (shared_device={})",
                                    shared_device
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "MFT не принял MFT_MESSAGE_SET_D3D_MANAGER ({:?}), работаем в CPU-режиме",
                                    e
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("MFCreateDXGIDeviceManager не удался ({:?}), CPU-режим", e);
                }
            }
        }

        // Включаем режим минимальной задержки (Low-Latency Mode) через MF_LOW_LATENCY и ICodecAPI.
        // SAFETY: `decoder` is a live IMFTransform; GetAttributes/SetUINT32 are optional hints.
        if let Ok(attrs) = unsafe { decoder.GetAttributes() } {
            // SAFETY: `attrs` is a live IMFAttributes store returned by the decoder.
            unsafe {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }
        const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
            GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
        if let Ok(codec_api) = decoder.cast::<ICodecAPI>() {
            let (preferred_var, fallback_var) = match codec {
                VideoCodec::HEVC => (VARIANT::from(true), VARIANT::from(1u32)),
                VideoCodec::H264 => (VARIANT::from(1u32), VARIANT::from(true)),
            };
            // SAFETY: `codec_api` is a live ICodecAPI on the active decoder.
            let set_res =
                unsafe { codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &preferred_var) }
                    .or_else(|_| {
                        // SAFETY: Fallback variant accommodates third-party MFTs with mismatched VT type.
                        unsafe { codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &fallback_var) }
                    });
            match set_res {
                Ok(_) => tracing::info!(
                    "Режим CODECAPI_AV_LOW_LATENCY_MODE успешно активирован в MFT декодере"
                ),
                Err(e) => tracing::warn!(
                    "Не удалось включить CODECAPI_AV_LOW_LATENCY_MODE в MFT: {:?}",
                    e
                ),
            }
        }

        // 1. Устанавливаем тип входных данных
        let input_subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::HEVC => MFVideoFormat_HEVC,
        };

        // SAFETY: MF is active and `input_type` is configured before SetInputType.
        let input_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        let frame_size = ((width as u64) << 32) | (height as u64);
        let frame_rate = (60u64 << 32) | 1u64;
        // SAFETY: `input_type` and `decoder` are valid COM interfaces initialized above.
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &input_subtype)?;
            input_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            let _ =
                input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            let _ = input_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
            decoder.SetInputType(0, &input_type, 0)?;
        }

        // 2. Выбираем нативный выходной тип NV12 из доступных типов самого MFT
        let mut layout = Nv12OutputLayout::from_dimensions(width, height);
        configure_nv12_output_type(&decoder, 0, &mut layout)?;

        let mut input_info = MFT_INPUT_STREAM_INFO::default();
        // SAFETY: Both media types are set, and the stream is the one configured above.
        unsafe {
            decoder.GetInputStreamInfo(0, &mut input_info)?;
        }

        // 3. Уведомляем MFT о начале стриминга (требуется некоторым драйверным и встроенным декодерам)
        // SAFETY: decoder полностью настроен (input + output типы заданы).
        unsafe {
            let _ = decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        tracing::info!(
            "Декодер Media Foundation MFT ({:?}) успешно настроен: visible={}x{}, coded={}x{} (stride={}, dxva={})",
            codec,
            layout.visible_width,
            layout.visible_height,
            layout.coded_width,
            layout.coded_height,
            layout.stride,
            dxva_enabled
        );

        Ok(Self {
            decoder: Some(decoder),
            d3d_manager,
            dxva_enabled,
            shared_device,
            layout,
            fps: 60,
            codec,
            output_stream_id: 0,
            frame_count: 0,
            next_sample_time_100ns: 0,
            input_slot: None,
            input_info,
            reusable_out_sample: None,
            reusable_out_buffer: None,
            reusable_out_cap: 0,
            _mf_lifetime: mf_lifetime,
            _com_guard: com_guard,
        })
    }

    pub fn set_fps(&mut self, fps: u32) {
        if fps > 0 {
            self.fps = fps;
        }
    }

    /// Текущий активный видеокодек
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Очистка внутренних очередей MFT декодера (например, при смене монитора или энкодера)
    pub fn flush(&mut self) {
        // SAFETY: `self.decoder` is an initialized IMFTransform held until Drop.
        unsafe {
            let _ = self.decoder().ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    fn pull_output_internal(
        &mut self,
        t0: Instant,
        out_buf: &mut Vec<u8>,
        allow_gpu: bool,
    ) -> Result<Option<DecodedFrameOutput>, DecodeError> {
        self.pull_output_attempts_internal(t0, out_buf, 0, allow_gpu)
    }

    fn drain_outputs(
        &mut self,
        t0: Instant,
        out_buf: &mut Vec<u8>,
        allow_gpu: bool,
    ) -> Result<Option<DecodedFrameOutput>, DecodeError> {
        let (latest, count) = drain_with(MAX_DRAIN_FRAMES, || {
            self.pull_output_internal(t0, out_buf, allow_gpu)
        })?;
        if count > 1 {
            tracing::trace!(drained = count, "drained multiple ready frames from MFT");
        }
        Ok(latest)
    }

    fn pull_output_attempts_internal(
        &mut self,
        t0: Instant,
        out_buf: &mut Vec<u8>,
        attempts: usize,
        allow_gpu: bool,
    ) -> Result<Option<DecodedFrameOutput>, DecodeError> {
        if attempts >= MAX_STREAM_CHANGES {
            return Err(DecodeError::ProcessOutputFailed(format!(
                "Превышено число переконфигураций потока MFT ({MAX_STREAM_CHANGES})"
            )));
        }

        // SAFETY: GetOutputStreamInfo читает требования к выходному буферу настроенного потока MFT.
        let stream_info = unsafe { self.decoder().GetOutputStreamInfo(self.output_stream_id)? };
        let mft_provides_samples = (stream_info.dwFlags
            & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32))
            != 0;

        let p_sample = if mft_provides_samples {
            std::mem::ManuallyDrop::new(None)
        } else {
            let row_stride = self.layout.stride.max(self.layout.coded_width) as usize;
            let min_nv12_size = row_stride
                .checked_mul(self.layout.coded_height as usize)
                .and_then(|y| y.checked_mul(3))
                .map(|total| total / 2)
                .ok_or_else(|| {
                    DecodeError::ProcessOutputFailed("Переполнение размера NV12 буфера".into())
                })?;
            let buffer_size = u32::try_from((stream_info.cbSize as usize).max(min_nv12_size))
                .map_err(|_| {
                    DecodeError::ProcessOutputFailed(
                        "Размер выходного буфера MFT превышает u32::MAX".into(),
                    )
                })?;

            if self.reusable_out_sample.is_none() || self.reusable_out_cap < buffer_size {
                // SAFETY: Создаём выровненный выходной буфер нужного размера и привязываем к IMFSample.
                unsafe {
                    let output_sample: IMFSample = MFCreateSample()?;
                    let output_buffer: IMFMediaBuffer =
                        create_media_buffer(buffer_size, stream_info.cbAlignment)?;
                    output_sample.AddBuffer(&output_buffer)?;
                    self.reusable_out_sample = Some(output_sample);
                    self.reusable_out_buffer = Some(output_buffer);
                    self.reusable_out_cap = buffer_size;
                }
            }
            if let Some(ref buf) = self.reusable_out_buffer {
                // SAFETY: Сбрасываем текущую длину переиспользуемого буфера перед передачей в MFT.
                unsafe {
                    let _ = buf.SetCurrentLength(0);
                }
            }
            let output_sample = self
                .reusable_out_sample
                .clone()
                .ok_or_else(|| DecodeError::ProcessOutputFailed("missing output sample".into()))?;
            std::mem::ManuallyDrop::new(Some(output_sample))
        };

        let mut output_data = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_stream_id,
            pSample: p_sample,
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };

        let mut status = 0u32;
        // SAFETY: output_data настроен согласно MFT_OUTPUT_STREAM_INFO; ownership ManuallyDrop возвращается сразу после вызова.
        let output_res = unsafe {
            self.decoder()
                .ProcessOutput(0, std::slice::from_mut(&mut output_data), &mut status)
        };

        let output_sample = std::mem::ManuallyDrop::into_inner(output_data.pSample);
        let _events = std::mem::ManuallyDrop::into_inner(output_data.pEvents);

        if let Err(e) = output_res {
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                // Декодер определил формат потока (SPS/PPS). Выбираем нативный тип NV12 и перевыделяем выходной буфер
                let dec = self.decoder().clone();
                configure_nv12_output_type(&dec, self.output_stream_id, &mut self.layout)?;
                self.reusable_out_buffer = None;
                self.reusable_out_sample = None;
                self.reusable_out_cap = 0;
                return self.pull_output_attempts_internal(t0, out_buf, attempts + 1, allow_gpu);
            }
            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            return Err(DecodeError::ProcessOutputFailed(format!("{:?}", e)));
        }

        if (output_data.dwStatus & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32) != 0 {
            let dec = self.decoder().clone();
            configure_nv12_output_type(&dec, self.output_stream_id, &mut self.layout)?;
            self.reusable_out_buffer = None;
            self.reusable_out_sample = None;
            self.reusable_out_cap = 0;
        }
        if (output_data.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32) != 0 {
            return Ok(None);
        }

        let sample = match output_sample {
            Some(s) => s,
            None => return Ok(None),
        };

        if allow_gpu && self.shared_device && self.dxva_enabled {
            // SAFETY: sample валиден; пробуем извлечь IMFDXGIBuffer и разделяемую ID3D11Texture2D.
            if let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) } {
                if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>() {
                    let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
                    // SAFETY: GetResource(ID3D11Texture2D::IID) при S_OK возвращает AddRef-нутый COM-указатель.
                    let res = unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex) };
                    if res.is_ok() && !raw_tex.is_null() {
                        // SAFETY: raw_tex валиден и владеет +1 COM-ссылкой, передаваемой в ID3D11Texture2D.
                        let texture = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
                        // SAFETY: `dxgi_buf` is a live IMFDXGIBuffer from `sample`.
                        let subresource = unsafe { dxgi_buf.GetSubresourceIndex()? };
                        if let Ok(reference) = AgileReference::new(&sample) {
                            let decode_time_us = t0.elapsed().as_micros() as u64;
                            return Ok(Some(DecodedFrameOutput::Gpu {
                                texture,
                                subresource,
                                lease: SurfaceLease {
                                    _sample: reference,
                                    _mf_lifetime: Arc::clone(&self._mf_lifetime),
                                },
                                crop: (self.layout.crop_x, self.layout.crop_y),
                                width: self.layout.visible_width,
                                height: self.layout.visible_height,
                                decode_time_us,
                            }));
                        }
                    }
                }
            }
        }

        // SAFETY: sample валиден; ConvertToContiguousBuffer и RAII MediaBufferLock гарантируют парный Lock/Unlock.
        let media_buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let lock = MediaBufferLock::lock(&media_buffer)?;

        if lock.cur_len == 0 || lock.ptr.is_null() {
            drop(lock);
            return Ok(None);
        }

        // Копируем в переиспользуемый выходной буфер (с кропом visible-области и упаковкой stride -> visible_width)
        // SAFETY: lock.ptr проверен на не-null и lock.cur_len > 0; память валидна на время жизни `lock`.
        let slice =
            unsafe { std::slice::from_raw_parts(lock.ptr as *const u8, lock.cur_len as usize) };
        let copy_res = copy_nv12_cropped(slice, self.layout, out_buf);
        drop(lock);
        copy_res?;

        let decode_time_us = t0.elapsed().as_micros() as u64;

        Ok(Some(DecodedFrameOutput::Cpu {
            width: self.layout.visible_width,
            height: self.layout.visible_height,
            decode_time_us,
        }))
    }

    fn acquire_input_slot(
        &mut self,
        needed: u32,
    ) -> Result<(IMFSample, IMFMediaBuffer), DecodeError> {
        let size = needed.max(self.input_info.cbSize).max(1);
        let align = self.input_info.cbAlignment;
        // Only transforms advertising synchronous consumption allow immediate reuse.
        // Otherwise release our references after ProcessInput and let MF retire the allocation.
        if self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 == 0 {
            let slot = InputSampleSlot::new(size, align)?;
            return Ok((slot.sample, slot.buffer));
        }
        let slot = match &self.input_slot {
            Some(slot) if slot.capacity >= size => slot,
            _ => self
                .input_slot
                .insert(InputSampleSlot::new(size.max(65536), align)?),
        };
        Ok((slot.sample.clone(), slot.buffer.clone()))
    }

    fn decode_internal(
        &mut self,
        compressed_nal: &[u8],
        out_buf: &mut Vec<u8>,
        allow_gpu: bool,
    ) -> Result<Option<DecodedFrameOutput>, DecodeError> {
        if compressed_nal.is_empty() {
            return Ok(None);
        }
        let t0 = Instant::now();

        let needed_len = u32::try_from(compressed_nal.len()).map_err(|_| {
            DecodeError::ProcessInputFailed("Размер входного NAL превышает u32::MAX".into())
        })?;
        let (sample, buffer) = self.acquire_input_slot(needed_len)?;

        {
            let lock = MediaBufferLock::lock(&buffer)?;
            if lock.ptr.is_null() {
                return Err(DecodeError::ProcessInputFailed(
                    "IMFMediaBuffer::Lock вернул null-указатель".into(),
                ));
            }
            if compressed_nal.len() > lock.max_len as usize {
                return Err(DecodeError::ProcessInputFailed(format!(
                    "Размер NAL ({}) превышает max_len буфера MFT ({})",
                    compressed_nal.len(),
                    lock.max_len
                )));
            }
            // SAFETY: lock.ptr не-null и валиден для записи минимум lock.max_len >= compressed_nal.len() байт.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    compressed_nal.as_ptr(),
                    lock.ptr,
                    compressed_nal.len(),
                );
            }
            lock.unlock()?;
        }

        let (time_100ns, frame_dur) =
            advance_sample_time(&mut self.next_sample_time_100ns, self.fps);
        // SAFETY: buffer разблокирован и вмещает needed_len байт; sample валиден.
        unsafe {
            buffer.SetCurrentLength(needed_len)?;
            let _ = sample.SetSampleTime(time_100ns);
            let _ = sample.SetSampleDuration(frame_dur);
        }
        self.frame_count = self.frame_count.saturating_add(1);

        // 2. Отправляем входной образец в MFT декодер, вычитывая все готовые кадры при MF_E_NOTACCEPTING.
        let mut drained: Option<DecodedFrameOutput> = None;
        // SAFETY: `self.decoder()` is initialized and `sample` contains a locked-and-released buffer.
        let input_res = unsafe { self.decoder().ProcessInput(0, &sample, 0) };
        if let Err(e) = input_res {
            let mut last_err = e;
            if last_err.code() == MF_E_NOTACCEPTING {
                let mut accepted = false;
                for _ in 0..MAX_INPUT_RETRIES {
                    if let Some(frame) = self.drain_outputs(t0, out_buf, allow_gpu)? {
                        drained = Some(frame);
                    }
                    // SAFETY: `self.decoder()` is initialized and `sample` remains valid until acceptance.
                    match unsafe { self.decoder().ProcessInput(0, &sample, 0) } {
                        Ok(()) => {
                            accepted = true;
                            break;
                        }
                        Err(retry_err) if retry_err.code() == MF_E_NOTACCEPTING => {
                            last_err = retry_err;
                        }
                        Err(retry_err) => {
                            last_err = retry_err;
                            break;
                        }
                    }
                }
                if !accepted {
                    self.flush();
                    return Err(DecodeError::ProcessInputFailed(format!(
                        "{last_err:?} (decoder flushed; keyframe required)"
                    )));
                }
            } else {
                self.flush();
                return Err(DecodeError::ProcessInputFailed(format!(
                    "{last_err:?} (decoder flushed; keyframe required)"
                )));
            }
        }

        // 3. Вычитываем все готовые кадры (оставляя самый свежий для минимальной задержки)
        match self.drain_outputs(t0, out_buf, allow_gpu)? {
            Some(frame) => Ok(Some(frame)),
            None => Ok(drained),
        }
    }

    /// Подача сжатых данных NAL и получение D3D11VA GPU-текстуры или CPU NV12 кадра в `out_buf`.
    pub fn decode_into_output(
        &mut self,
        compressed_nal: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrameOutput>, DecodeError> {
        self.decode_internal(compressed_nal, out_buf, true)
    }

    /// Подача сжатых данных NAL и декодирование в предоставленный буфер (Zero-Allocation в установившемся режиме)
    pub fn decode_into(
        &mut self,
        compressed_nal: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32, u64)>, DecodeError> {
        match self.decode_internal(compressed_nal, out_buf, false)? {
            Some(DecodedFrameOutput::Cpu {
                width,
                height,
                decode_time_us,
            }) => Ok(Some((width, height, decode_time_us))),
            Some(DecodedFrameOutput::Gpu {
                width,
                height,
                decode_time_us,
                ..
            }) => Ok(Some((width, height, decode_time_us))),
            None => Ok(None),
        }
    }

    /// Подача сжатых данных NAL и извлечение декодированного кадра (NV12)
    pub fn decode(&mut self, compressed_nal: &[u8]) -> Result<Option<DecodedFrame>, DecodeError> {
        let cap = (self.layout.visible_width as usize)
            .checked_mul(self.layout.visible_height as usize)
            .and_then(|y| y.checked_mul(3))
            .map(|total| total / 2)
            .ok_or_else(|| {
                DecodeError::ProcessOutputFailed("Переполнение размера NV12 буфера".into())
            })?;
        let mut data = Vec::with_capacity(cap);
        if let Some((w, h, lat)) = self.decode_into(compressed_nal, &mut data)? {
            Ok(Some(DecodedFrame {
                width: w,
                height: h,
                data,
                latency_us: lat,
            }))
        } else {
            Ok(None)
        }
    }
}

impl Drop for MftVideoDecoder {
    fn drop(&mut self) {
        // Release pooled samples and buffers before ending streaming and shutting down the MFT.
        drop(self.input_slot.take());
        drop(self.reusable_out_buffer.take());
        drop(self.reusable_out_sample.take());
        if let Some(decoder) = self.decoder.take() {
            // SAFETY: The transform is live and configured until released immediately below.
            unsafe {
                let _ = decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                if let Ok(shutdown) = decoder.cast::<IMFShutdown>() {
                    let _ = shutdown.Shutdown();
                }
            }
            drop(decoder);
        }
        drop(self.d3d_manager.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a D3D11 device with NV12 support"]
    fn real_nv12_render_copy() {
        use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};
        let device = create_video_d3d11_device().unwrap();
        for width in [0, 321, u32::MAX] {
            assert!(crate::renderer::nv12_target(&device, width, 240).is_err());
        }
        let other = create_video_d3d11_device().unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 324,
            Height: 244,
            ArraySize: 2,
            MipLevels: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let black = vec![16u8; 324 * 244 * 3 / 2];
        let mut white = black.clone();
        white[2 * 324 + 2] = 235;
        let data = [black.as_ptr(), white.as_ptr()].map(|ptr| D3D11_SUBRESOURCE_DATA {
            pSysMem: ptr.cast(),
            SysMemPitch: 324,
            ..Default::default()
        });
        let mut texture = None;
        // SAFETY: One full NV12 buffer per array slice, live through creation.
        unsafe {
            device
                .CreateTexture2D(&desc, Some(data.as_ptr()), Some(&mut texture))
                .unwrap();
        }
        let texture = texture.unwrap();
        assert_eq!(
            probe::texture_level(&device, &texture, 0, (2, 2)).unwrap(),
            16
        );
        assert_eq!(
            probe::texture_level(&device, &texture, 1, (2, 2)).unwrap(),
            235
        );
        assert!(probe::texture_level(&device, &texture, 2, (2, 2)).is_err());
        assert!(probe::texture_level(&device, &texture, 1, (1, 0)).is_err());
        assert!(probe::texture_level(&device, &texture, 1, (6, 0)).is_err());
        assert!(probe::texture_level(&other, &texture, 1, (0, 0)).is_err());
    }

    #[test]
    #[ignore = "requires Windows H.264 media components"]
    fn real_avc_shared_device() {
        let device = create_video_d3d11_device().unwrap();
        assert!(
            MftVideoDecoder::trial_decode(VideoCodec::H264, Some(device))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    #[ignore = "requires Windows H.264 media components"]
    fn real_avc_retained_sample() {
        let mut decoder = MftVideoDecoder::new(320, 240, VideoCodec::H264).unwrap();
        decoder.input_info.dwFlags &= !(MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32);
        let (held_sample, held_buffer) = decoder.acquire_input_slot(128).unwrap();
        let (next_sample, next_buffer) = decoder.acquire_input_slot(128).unwrap();
        assert_ne!(held_sample.as_raw(), next_sample.as_raw());
        assert_ne!(held_buffer.as_raw(), next_buffer.as_raw());
    }

    #[test]
    #[ignore = "requires Windows H.264 media components"]
    fn real_avc_decode() {
        assert!(MftVideoDecoder::trial_decode(VideoCodec::H264, None)
            .unwrap()
            .is_some());
    }

    #[test]
    #[ignore = "requires Windows HEVC media components"]
    fn real_hevc_shared_device() {
        let device = create_video_d3d11_device().unwrap();
        assert!(
            MftVideoDecoder::trial_decode(VideoCodec::HEVC, Some(device))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    #[ignore = "requires Windows HEVC media components"]
    fn real_hevc_decode() {
        assert!(MftVideoDecoder::trial_decode(VideoCodec::HEVC, None)
            .unwrap()
            .is_some());
    }

    #[test]
    fn aperture_crops_coded_1088_to_visible_1080() {
        let mut layout = Nv12OutputLayout::from_dimensions(1920, 1088);
        layout.stride = 2048;
        layout.apply_aperture(0, 0, 1920, 1080);
        assert_eq!(layout.coded_width, 1920);
        assert_eq!(layout.coded_height, 1088);
        assert_eq!(layout.stride, 2048);
        assert_eq!(layout.visible_width, 1920);
        assert_eq!(layout.visible_height, 1080);
        assert_eq!(layout.crop_x, 0);
        assert_eq!(layout.crop_y, 0);

        // Выходящий за границы coded-кадра кроп должен игнорироваться.
        layout.apply_aperture(0, 16, 1920, 1080);
        assert_eq!(layout.visible_height, 1080);
        assert_eq!(layout.crop_y, 0);
    }

    #[test]
    fn copy_nv12_cropped_removes_stride_and_coded_bottom_rows() {
        let layout = Nv12OutputLayout {
            coded_width: 6,
            coded_height: 6,
            stride: 8,
            visible_width: 4,
            visible_height: 4,
            crop_x: 2,
            crop_y: 0,
        };
        // Y: 6 строк по 8 байт; UV: 3 строки по 8 байт -> 72 байта
        let mut src = vec![0xFFu8; 8 * 6 + 8 * 3];
        for row in 0..4usize {
            for col in 0..4usize {
                src[row * 8 + (2 + col)] = (row * 10 + col) as u8;
            }
        }
        let uv_base = 8 * 6;
        for row in 0..2usize {
            for col in 0..4usize {
                src[uv_base + row * 8 + (2 + col)] = (100 + row * 10 + col) as u8;
            }
        }

        let mut out = Vec::new();
        copy_nv12_cropped(&src, layout, &mut out).expect("valid strided NV12 crop");
        assert_eq!(out.len(), 4 * 4 + 4 * 2);
        // Проверяем, что Y-строки (0..4) и UV-строки (0..2) извлечены без padding и нижних строк (4..6).
        for row in 0..4usize {
            for col in 0..4usize {
                assert_eq!(out[row * 4 + col], (row * 10 + col) as u8);
            }
        }
        let out_uv = 16;
        for row in 0..2usize {
            for col in 0..4usize {
                assert_eq!(out[out_uv + row * 4 + col], (100 + row * 10 + col) as u8);
            }
        }
    }

    #[test]
    fn copy_nv12_cropped_rejects_undersized_buffer() {
        let layout = Nv12OutputLayout {
            coded_width: 1920,
            coded_height: 1088,
            stride: 2048,
            visible_width: 1920,
            visible_height: 1080,
            crop_x: 0,
            crop_y: 0,
        };
        let undersized = vec![0u8; 2048 * 1080];
        let mut out = Vec::new();
        let err = copy_nv12_cropped(&undersized, layout, &mut out).unwrap_err();
        assert!(matches!(err, DecodeError::ProcessOutputFailed(_)));
        assert!(out.is_empty());
    }

    #[test]
    fn com_and_mf_guards_balance_nested_init_without_leaks() {
        let c1 = ComInitGuard::init_mta();
        let c2 = ComInitGuard::init_mta();
        let m1 = MfStartupGuard::startup().expect("MFStartup 1");
        let m2 = MfStartupGuard::startup().expect("MFStartup 2");
        drop(m2);
        drop(m1);
        drop(c2);
        drop(c1);
    }

    #[test]
    fn alignment_mask_converts_stream_boundaries_safely() {
        assert_eq!(alignment_mask(0), None);
        assert_eq!(alignment_mask(1), None);
        assert_eq!(alignment_mask(2), Some(1));
        assert_eq!(alignment_mask(16), Some(15));
        assert_eq!(alignment_mask(64), Some(63));
        assert_eq!(alignment_mask(15), Some(15));
        assert_eq!(alignment_mask(u32::MAX), None);
    }

    #[test]
    fn drain_with_collects_multiple_ready_frames_up_to_bound() {
        let mut empty = std::iter::empty::<Result<Option<u32>, ()>>();
        assert_eq!(
            drain_with(4, || empty.next().unwrap_or(Ok(None))),
            Ok((None, 0))
        );

        let mut single = [Ok::<_, ()>(Some(7))].into_iter();
        assert_eq!(
            drain_with(4, || single.next().unwrap_or(Ok(None))),
            Ok((Some(7), 1))
        );

        let mut multi = [Ok::<_, ()>(Some(1)), Ok(Some(2)), Ok(Some(3))].into_iter();
        assert_eq!(
            drain_with(4, || multi.next().unwrap_or(Ok(None))),
            Ok((Some(3), 3))
        );

        let mut infinite = 1u32..;
        assert_eq!(
            drain_with::<u32, ()>(MAX_DRAIN_FRAMES, || Ok(infinite.next())),
            Ok((Some(MAX_DRAIN_FRAMES as u32), MAX_DRAIN_FRAMES))
        );
    }

    #[test]
    fn sample_timestamps_stay_monotonic_across_fps_changes() {
        let mut next = 0i64;
        let mut prev = -1i64;
        for fps in [30, 30, 60, 120, 240, 15, 0] {
            let (ts, dur) = advance_sample_time(&mut next, fps);
            assert!(dur > 0);
            assert!(ts > prev);
            prev = ts;
        }
    }

    #[test]
    fn surface_lease_drop_order_releases_sample_before_mf_lifetime() {
        use std::sync::Mutex;
        struct Tracked<'a> {
            name: &'static str,
            log: &'a Mutex<Vec<&'static str>>,
        }
        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.log.lock().unwrap().push(self.name);
            }
        }
        struct OrderCheck<'a> {
            _sample: Tracked<'a>,
            _mf_lifetime: Arc<Tracked<'a>>,
        }
        let log = Mutex::new(Vec::new());
        let lifetime = Arc::new(Tracked {
            name: "mf_shutdown",
            log: &log,
        });
        let decoder_ref = Arc::clone(&lifetime);
        let lease = OrderCheck {
            _sample: Tracked {
                name: "sample",
                log: &log,
            },
            _mf_lifetime: Arc::clone(&lifetime),
        };
        drop(lifetime);
        drop(decoder_ref);
        assert!(log.lock().unwrap().is_empty());
        drop(lease);
        assert_eq!(*log.lock().unwrap(), vec!["sample", "mf_shutdown"]);
    }

    #[test]
    fn negative_nv12_stride_is_rejected() {
        let _com = ComInitGuard::init_mta();
        let _mf = MfStartupGuard::startup().expect("MFStartup");
        // SAFETY: MF is active on this thread.
        let mt: IMFMediaType = unsafe { MFCreateMediaType().expect("MFCreateMediaType") };
        // SAFETY: `mt` is a valid IMFMediaType.
        unsafe {
            mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, (-1920i32) as u32)
                .expect("set negative stride");
        }
        assert!(read_nv12_stride(&mt, 1920).is_err());
        // SAFETY: `mt` is a valid IMFMediaType.
        unsafe {
            mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, 2048)
                .expect("set positive stride");
        }
        assert_eq!(read_nv12_stride(&mt, 1920).unwrap(), 2048);
    }

    #[test]
    fn layout_refresh_resets_stale_aperture_when_coded_size_changes() {
        let _com = ComInitGuard::init_mta();
        let _mf = MfStartupGuard::startup().expect("MFStartup");
        let mut layout = Nv12OutputLayout {
            coded_width: 1920,
            coded_height: 1088,
            stride: 2048,
            visible_width: 1920,
            visible_height: 1080,
            crop_x: 0,
            crop_y: 0,
        };
        // SAFETY: MF is active on this thread.
        let same_size: IMFMediaType = unsafe { MFCreateMediaType().expect("MFCreateMediaType") };
        // SAFETY: `same_size` is a valid IMFMediaType.
        unsafe {
            same_size
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1088u64)
                .expect("set frame size");
        }
        refresh_layout_from_media_type(&same_size, &mut layout, false).unwrap();
        assert_eq!((layout.visible_width, layout.visible_height), (1920, 1080));

        // SAFETY: MF is active on this thread.
        let resized: IMFMediaType = unsafe { MFCreateMediaType().expect("MFCreateMediaType") };
        // SAFETY: `resized` is a valid IMFMediaType.
        unsafe {
            resized
                .SetUINT64(&MF_MT_FRAME_SIZE, (1280u64 << 32) | 720u64)
                .expect("set resized frame size");
        }
        refresh_layout_from_media_type(&resized, &mut layout, false).unwrap();
        assert_eq!(
            (
                layout.coded_width,
                layout.coded_height,
                layout.visible_width,
                layout.visible_height,
                layout.crop_x,
                layout.crop_y
            ),
            (1280, 720, 1280, 720, 0, 0)
        );
    }

    #[test]
    #[ignore = "requires a D3D11 device with multithread protection"]
    fn real_device_enables_context_multithread_protection() {
        let device = create_video_d3d11_device().unwrap();
        assert!(is_multithread_protected(&device));
    }
}
