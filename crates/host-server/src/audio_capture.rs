//! # Windows WASAPI System Audio Loopback Capture
//!
//! Захватывает весь системный звук хоста (игры, браузер, системные звуки)
//! напрямую из аудиовыхода Windows через WASAPI Loopback без сторонних виртуальных кабелей.
//! Преобразует аудио в компактный 16-битный PCM стерео поток (48 кГц) с ультранизкой задержкой (~5-10 мс).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, RPC_E_DISCONNECTED};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_BUFFER_ERROR,
    AUDCLNT_E_CPUUSAGE_EXCEEDED, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_ENDPOINT_CREATE_FAILED, AUDCLNT_E_NOT_INITIALIZED, AUDCLNT_E_NOT_STOPPED,
    AUDCLNT_E_OUT_OF_ORDER, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const TARGET_SAMPLE_RATE: u32 = 48_000;
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 384_000;
/// One 10 ms stereo PCM16 frame (480 stereo samples = 1920 bytes) to match Opus framing
/// without splitting a single 10 ms capture packet into multiple callbacks.
const MAX_AUDIO_CHUNK_BYTES: usize = 480 * 4;
const MAX_AUDIO_CHUNK_I16: usize = MAX_AUDIO_CHUNK_BYTES / std::mem::size_of::<i16>();

const WAVE_FORMAT_PCM_TAG: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
const AUDCLNT_BUFFERFLAGS_SILENT_FLAG: u32 =
    windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;

const KSDATAFORMAT_SUBTYPE_PCM_GUID: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

const INITIAL_REINIT_BACKOFF_MS: u64 = 100;
const MAX_REINIT_BACKOFF_MS: u64 = 2000;
const STABLE_SESSION_DURATION: Duration = Duration::from_secs(5);

pub(crate) const HRESULT_ERROR_NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);
const HRESULT_RPC_S_SERVER_UNAVAILABLE: HRESULT = HRESULT(0x8007_06BA_u32 as i32);

const WAIT_OBJECT_0_RAW: u32 = 0;
const WAIT_TIMEOUT_RAW: u32 = 258;
const WAIT_FAILED_RAW: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    AudioReady,
    StopRequested,
    Timeout,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedWaveFormat {
    sample_rate: u32,
    channels: usize,
    block_align: usize,
    bits_per_sample: u16,
    sample_format: SampleFormat,
    channel_mask: u32,
}

struct CoTaskMemGuard(*mut std::ffi::c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: GetMixFormat and GetId return storage allocated by the COM allocator.
            unsafe {
                CoTaskMemFree(Some(self.0));
            }
        }
    }
}

pub fn device_id(
    device: &windows::Win32::Media::Audio::IMMDevice,
) -> windows::core::Result<String> {
    // SAFETY: GetId returns a COM-allocated, null-terminated string owned by the guard.
    unsafe {
        let raw = device.GetId()?;
        if raw.is_null() {
            return Err(windows::Win32::Foundation::E_POINTER.into());
        }
        let _guard = CoTaskMemGuard(raw.as_ptr().cast());
        raw.to_string()
            .map_err(|_| windows::Win32::Foundation::E_INVALIDARG.into())
    }
}

pub struct ComInitGuard(std::marker::PhantomData<*mut ()>);

impl ComInitGuard {
    pub fn init_mta() -> windows::core::Result<Self> {
        // SAFETY: Initialize this worker's apartment. The guard cannot move to a different thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        // SAFETY: Both S_OK and S_FALSE require a matching CoUninitialize on this thread.
        unsafe { CoUninitialize() };
    }
}

pub(crate) struct EventHandleGuard(HANDLE);

// SAFETY: Win32 event kernel objects are synchronized by the OS and safe to signal
// and wait on across threads; Drop closes the handle once after all owners finish.
unsafe impl Send for EventHandleGuard {}
unsafe impl Sync for EventHandleGuard {}

pub(crate) struct MmcssGuard {
    handle: *mut std::ffi::c_void,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl MmcssGuard {
    pub(crate) fn enter(task_name: &str) -> Option<Self> {
        #[link(name = "avrt")]
        extern "system" {
            fn AvSetMmThreadCharacteristicsW(
                task_name: *const u16,
                task_index: *mut u32,
            ) -> *mut std::ffi::c_void;
        }
        let wide: Vec<u16> = task_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut task_index = 0u32;
        // SAFETY: `wide` is null-terminated UTF-16 and `task_index` is valid writable storage.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(wide.as_ptr(), &mut task_index) };
        if handle.is_null() {
            tracing::debug!(task = task_name, "MMCSS registration unavailable");
            None
        } else {
            Some(Self {
                handle,
                _not_send: std::marker::PhantomData,
            })
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        #[link(name = "avrt")]
        extern "system" {
            fn AvRevertMmThreadCharacteristics(avrt_handle: *mut std::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `AvSetMmThreadCharacteristicsW` on this thread.
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.handle);
            }
        }
    }
}

pub struct RenderStream {
    render: IAudioRenderClient,
    client: IAudioClient,
    event: Option<EventHandleGuard>,
    _timer: Option<core_transport::ScopedTimerPeriod>,
    block_align: usize,
}

struct PendingRender<'a> {
    release: &'a dyn Fn(u32) -> windows::core::Result<()>,
    pending: bool,
}

impl Drop for PendingRender<'_> {
    fn drop(&mut self) {
        if self.pending {
            let _ = (self.release)(0);
        }
    }
}

// SAFETY: get must return exclusive storage for frames * block_align bytes.
// release ends that access on the same thread, with zero discarding a shared-mode packet.
unsafe fn write_render_packet(
    frames: u32,
    block_align: usize,
    get: impl FnOnce(u32) -> windows::core::Result<*mut u8>,
    release: impl Fn(u32) -> windows::core::Result<()>,
    fill: impl FnOnce(&mut [u8]),
) -> windows::core::Result<()> {
    if frames == 0 {
        return Ok(());
    }
    let len = (frames as usize)
        .checked_mul(block_align)
        .filter(|&n| n > 0 && n <= isize::MAX as usize)
        .ok_or(windows::Win32::Foundation::E_INVALIDARG)?;
    let ptr = get(frames)?;
    let mut packet = PendingRender {
        release: &release,
        pending: true,
    };
    if ptr.is_null() {
        return Err(windows::Win32::Foundation::E_POINTER.into());
    }
    // SAFETY: GetBuffer grants this exact writable range until ReleaseBuffer.
    // Initialize it before constructing a Rust reference, including any unused channels.
    let bytes = unsafe {
        ptr.write_bytes(0, len);
        std::slice::from_raw_parts_mut(ptr, len)
    };
    fill(bytes);
    packet.pending = false;
    release(frames)
}

impl RenderStream {
    pub fn start(&self, label: &str, log_volume: bool) -> windows::core::Result<u32> {
        // SAFETY: open initialized this shared-mode client and owns its event and service.
        unsafe {
            crate::audio::disable_session_ducking(&self.client, label, log_volume);
            let frames = self.client.GetBufferSize()?;
            self.client.Start()?;
            Ok(frames)
        }
    }

    pub fn padding(&self) -> windows::core::Result<u32> {
        // SAFETY: the initialized client stays alive for the entire call.
        unsafe { self.client.GetCurrentPadding() }
    }

    pub fn stop(&self) -> windows::core::Result<()> {
        // SAFETY: the initialized client stays alive for the entire call.
        unsafe { self.client.Stop() }
    }

    pub fn write(
        &mut self,
        frames: u32,
        fill: impl FnOnce(&mut [u8]),
    ) -> windows::core::Result<()> {
        // SAFETY: block_align comes from the format passed to Initialize. Both
        // operations use the same exclusive borrow of the shared-mode stream.
        unsafe {
            write_render_packet(
                frames,
                self.block_align,
                |n| self.render.GetBuffer(n),
                |n| self.render.ReleaseBuffer(n, 0),
                fill,
            )
        }
    }

    pub fn wait(&self) {
        if let Some(event) = &self.event {
            if event.wait_timeout(Duration::from_millis(40)) == WaitOutcome::Failed {
                std::thread::sleep(Duration::from_millis(5));
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(crate) fn wait_or_stop(&self, stop: Option<&EventHandleGuard>) -> WaitOutcome {
        match (&self.event, stop) {
            (Some(event), Some(stop)) => event.wait_with_stop(stop, 40),
            (Some(event), None) => event.wait_timeout(Duration::from_millis(40)),
            (None, Some(stop)) => match stop.wait_timeout(Duration::from_millis(5)) {
                WaitOutcome::AudioReady => WaitOutcome::StopRequested,
                other => other,
            },
            (None, None) => {
                std::thread::sleep(Duration::from_millis(5));
                WaitOutcome::Timeout
            }
        }
    }

    pub fn open<T>(
        device: &windows::Win32::Media::Audio::IMMDevice,
        duration: i64,
        canonical: T,
        parse: impl Fn(*const WAVEFORMATEX) -> windows::core::Result<T>,
    ) -> windows::core::Result<(Self, T)> {
        use windows::Win32::Media::Audio::{
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        };
        let pcm = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: TARGET_SAMPLE_RATE,
            nAvgBytesPerSec: TARGET_SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: fresh client for each attempt, valid PCM or COM mix format, event outlives client.
        unsafe {
            for events in [true, false] {
                let event = if events {
                    let Some(ev) = EventHandleGuard::create_auto_reset() else {
                        continue;
                    };
                    Some(ev)
                } else {
                    None
                };
                let flags = if events {
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                } else {
                    0
                };
                for mix in [false, true] {
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                    let _guard;
                    let (ptr, convert) = if mix {
                        let ptr = client.GetMixFormat()?;
                        _guard = CoTaskMemGuard(ptr.cast());
                        (ptr as *const _, 0)
                    } else {
                        (
                            &pcm as *const _,
                            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        )
                    };
                    if let Err(e) = client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags | convert,
                        duration,
                        0,
                        ptr,
                        None,
                    ) {
                        if !events && mix {
                            return Err(e);
                        }
                        continue;
                    }
                    if let Some(ev) = &event {
                        if ev.attach(&client).is_err() {
                            break;
                        }
                    }
                    let timer = (!events).then(|| core_transport::ScopedTimerPeriod::set(1));
                    let fmt = if mix { parse(ptr)? } else { canonical };
                    let block_align = usize::from((*ptr).nBlockAlign);
                    let render = client.GetService()?;
                    return Ok((
                        Self {
                            render,
                            client,
                            event,
                            _timer: timer,
                            block_align,
                        },
                        fmt,
                    ));
                }
            }
        }
        Err(windows::core::Error::from(
            windows::Win32::Foundation::E_FAIL,
        ))
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        lp_event_attributes: *const std::ffi::c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn SetEvent(h_event: *mut std::ffi::c_void) -> i32;
    fn WaitForSingleObject(h_handle: *mut std::ffi::c_void, dw_milliseconds: u32) -> u32;
    fn WaitForMultipleObjects(
        n_count: u32,
        lp_handles: *const *mut std::ffi::c_void,
        b_wait_all: i32,
        dw_milliseconds: u32,
    ) -> u32;
}

impl EventHandleGuard {
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> WaitOutcome {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: the guard owns this event for the entire wait.
        let status = unsafe { WaitForSingleObject(self.0 .0, ms) };
        match status {
            WAIT_OBJECT_0_RAW => WaitOutcome::AudioReady,
            WAIT_TIMEOUT_RAW => WaitOutcome::Timeout,
            WAIT_FAILED_RAW => WaitOutcome::Failed,
            _ => WaitOutcome::Failed,
        }
    }

    pub(crate) fn wait_with_stop(&self, stop: &EventHandleGuard, timeout_ms: u32) -> WaitOutcome {
        let handles = [self.0 .0, stop.0 .0];
        // SAFETY: both event guards remain valid for the entire wait.
        let status = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
        match status {
            WAIT_OBJECT_0_RAW => WaitOutcome::AudioReady,
            x if x == WAIT_OBJECT_0_RAW + 1 => WaitOutcome::StopRequested,
            WAIT_TIMEOUT_RAW => WaitOutcome::Timeout,
            WAIT_FAILED_RAW => WaitOutcome::Failed,
            _ => WaitOutcome::Failed,
        }
    }

    pub(crate) fn signal(&self) {
        // SAFETY: `self.0` is a valid Win32 event handle owned by this guard.
        unsafe {
            let _ = SetEvent(self.0 .0);
        }
    }

    fn attach(&self, client: &IAudioClient) -> windows::core::Result<()> {
        // SAFETY: the client is initialized with EVENTCALLBACK and dropped before the guard.
        unsafe { client.SetEventHandle(self.0) }
    }

    pub(crate) fn create_manual_reset() -> Option<Self> {
        // SAFETY: null security attributes and name, manual-reset event, initially nonsignaled.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        let handle = HANDLE(raw);
        (!handle.is_invalid()).then_some(Self(handle))
    }

    fn create_auto_reset() -> Option<Self> {
        // SAFETY: null security attributes and name, auto-reset event, initially nonsignaled.
        let raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        let handle = HANDLE(raw);
        (!handle.is_invalid()).then_some(Self(handle))
    }
}

impl Drop for EventHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` — валидный Win32 event HANDLE, созданный через `CreateEventW`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Валидация `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` перед разыменованием расширенных полей и декодированием PCM/Float.
fn validate_wave_format(pwfx_ptr: *const WAVEFORMATEX) -> Result<ValidatedWaveFormat, String> {
    if pwfx_ptr.is_null() {
        return Err("GetMixFormat вернул null указатель WAVEFORMATEX".into());
    }

    // SAFETY: `pwfx_ptr` проверен на null и указывает минимум на заголовок `WAVEFORMATEX`.
    let wfx = unsafe { std::ptr::read_unaligned(pwfx_ptr) };
    let format_tag = wfx.wFormatTag;
    let channels_u16 = wfx.nChannels;
    let sample_rate = wfx.nSamplesPerSec;
    let block_align_u16 = wfx.nBlockAlign;
    let bits_per_sample = wfx.wBitsPerSample;
    let cb_size = wfx.cbSize;

    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(format!(
            "Некорректная частота дискретизации nSamplesPerSec={sample_rate}"
        ));
    }
    if channels_u16 == 0 {
        return Err("Некорректное число каналов nChannels == 0".into());
    }
    if block_align_u16 == 0 {
        return Err("Некорректное выравнивание блока nBlockAlign == 0".into());
    }

    let min_extensible_cb_size =
        (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16;
    let mut channel_mask = 0u32;

    let sample_format = match format_tag {
        WAVE_FORMAT_PCM_TAG => match bits_per_sample {
            16 => SampleFormat::Pcm16,
            24 => SampleFormat::Pcm24,
            32 => SampleFormat::Pcm32,
            other => {
                return Err(format!(
                    "Неподдерживаемая разрядность PCM: wBitsPerSample={}",
                    other
                ));
            }
        },
        WAVE_FORMAT_IEEE_FLOAT_TAG => {
            if bits_per_sample != 32 {
                return Err(format!(
                    "Некорректная разрядность IEEE Float: ожидалось 32, получено {}",
                    bits_per_sample
                ));
            }
            SampleFormat::Float32
        }
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            if cb_size < min_extensible_cb_size {
                return Err(format!(
                    "WAVEFORMATEXTENSIBLE cbSize={} меньше требуемых {} байт",
                    cb_size, min_extensible_cb_size
                ));
            }
            // SAFETY: `cbSize >= 22` подтверждает, что буфер вмещает полный `WAVEFORMATEXTENSIBLE`.
            let ext_ptr = pwfx_ptr as *const WAVEFORMATEXTENSIBLE;
            let sub_format = unsafe { std::ptr::addr_of!((*ext_ptr).SubFormat).read_unaligned() };
            channel_mask = unsafe { std::ptr::addr_of!((*ext_ptr).dwChannelMask).read_unaligned() };

            if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID {
                if bits_per_sample != 32 {
                    return Err(format!(
                        "Некорректная разрядность EXTENSIBLE IEEE Float: {}",
                        bits_per_sample
                    ));
                }
                SampleFormat::Float32
            } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM_GUID {
                match bits_per_sample {
                    16 => SampleFormat::Pcm16,
                    24 => SampleFormat::Pcm24,
                    32 => SampleFormat::Pcm32,
                    other => {
                        return Err(format!(
                            "Неподдерживаемая разрядность EXTENSIBLE PCM: {}",
                            other
                        ));
                    }
                }
            } else {
                return Err(format!(
                    "Неподдерживаемый SubFormat WAVEFORMATEXTENSIBLE: {:?}",
                    sub_format
                ));
            }
        }
        other => {
            return Err(format!("Неподдерживаемый wFormatTag: {:#06x}", other));
        }
    };

    let channels = usize::from(channels_u16);
    let bytes_per_sample = usize::from(bits_per_sample) / 8;
    let expected_block_align = channels.saturating_mul(bytes_per_sample);
    let block_align = usize::from(block_align_u16);
    if block_align != expected_block_align {
        return Err(format!(
            "Несоответствие nBlockAlign={} ожидаемому размеру кадра {}",
            block_align, expected_block_align
        ));
    }

    Ok(ValidatedWaveFormat {
        sample_rate,
        channels,
        block_align,
        bits_per_sample,
        sample_format,
        channel_mask,
    })
}

/// Zero-allocation streaming stereo i16 resampler to 48 kHz.
/// Uses fractional box-averaging when downsampling to suppress aliasing and linear interpolation when upsampling.
struct LinearStereoResampler {
    src_rate: u32,
    step: f64,
    pos: f64,
    prev_frame: [i16; 2],
    has_prev: bool,
    down_weight: f64,
    down_phase: f64,
    down_acc: [f64; 2],
}

impl LinearStereoResampler {
    fn new(src_rate: u32) -> Self {
        let safe_src = src_rate.max(1);
        Self {
            src_rate: safe_src,
            step: f64::from(safe_src) / f64::from(TARGET_SAMPLE_RATE),
            pos: 0.0,
            prev_frame: [0, 0],
            has_prev: false,
            down_weight: f64::from(TARGET_SAMPLE_RATE) / f64::from(safe_src),
            down_phase: 0.0,
            down_acc: [0.0, 0.0],
        }
    }

    #[inline]
    fn lerp_i16(a: i16, b: i16, frac: f64) -> i16 {
        let v = f64::from(a) + (f64::from(b) - f64::from(a)) * frac;
        v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
    }

    fn resample_into(&mut self, input_stereo: &[i16], out: &mut Vec<i16>) {
        out.clear();
        let n = input_stereo.len() / 2;
        if n == 0 {
            return;
        }
        if self.src_rate == TARGET_SAMPLE_RATE {
            out.extend_from_slice(&input_stereo[..n * 2]);
            return;
        }
        if self.src_rate > TARGET_SAMPLE_RATE {
            for frame in input_stereo[..n * 2].chunks_exact(2) {
                let l = f64::from(frame[0]);
                let r = f64::from(frame[1]);
                let mut remaining = self.down_weight;
                while remaining > 0.0 {
                    let needed = 1.0 - self.down_phase;
                    if remaining + 1e-12 >= needed {
                        let take = needed.min(remaining);
                        self.down_acc[0] += l * take;
                        self.down_acc[1] += r * take;
                        out.push(
                            self.down_acc[0]
                                .round()
                                .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                                as i16,
                        );
                        out.push(
                            self.down_acc[1]
                                .round()
                                .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                                as i16,
                        );
                        self.down_acc = [0.0, 0.0];
                        self.down_phase = 0.0;
                        remaining = (remaining - take).max(0.0);
                    } else {
                        self.down_acc[0] += l * remaining;
                        self.down_acc[1] += r * remaining;
                        self.down_phase += remaining;
                        remaining = 0.0;
                    }
                }
            }
            return;
        }

        while self.has_prev && self.pos < 0.0 {
            let frac = (self.pos + 1.0).clamp(0.0, 1.0);
            out.push(Self::lerp_i16(self.prev_frame[0], input_stereo[0], frac));
            out.push(Self::lerp_i16(self.prev_frame[1], input_stereo[1], frac));
            self.pos += self.step;
        }

        if self.pos < 0.0 {
            self.pos = 0.0;
        }

        loop {
            let idx = self.pos.floor() as usize;
            if idx + 1 >= n {
                break;
            }
            let frac = self.pos - (idx as f64);
            let base = idx * 2;
            out.push(Self::lerp_i16(
                input_stereo[base],
                input_stereo[base + 2],
                frac,
            ));
            out.push(Self::lerp_i16(
                input_stereo[base + 1],
                input_stereo[base + 3],
                frac,
            ));
            self.pos += self.step;
        }

        let last_base = (n - 1) * 2;
        self.prev_frame = [input_stereo[last_base], input_stereo[last_base + 1]];
        self.has_prev = true;
        self.pos -= n as f64;
    }
}

// SAFETY: For a non-silent packet, data must be readable for frames * block_align
// bytes until release is called, and must not overlap the scratch buffer.
unsafe fn copy_capture_packet(
    scratch: &mut [u8],
    block_align: usize,
    data: *const u8,
    frames: u32,
    flags: u32,
    release: impl FnOnce(u32) -> windows::core::Result<()>,
) -> windows::core::Result<&[u8]> {
    if frames == 0 {
        return Ok(&[]);
    }
    if flags & AUDCLNT_BUFFERFLAGS_SILENT_FLAG != 0 || data.is_null() {
        release(frames)?;
        return Ok(&[]);
    }
    let Some(dst) = (frames as usize)
        .checked_mul(block_align)
        .and_then(|len| scratch.get_mut(..len))
    else {
        release(frames)?;
        return Err(windows::Win32::Foundation::E_UNEXPECTED.into());
    };
    // SAFETY: The WASAPI packet is still held. A byte slice requires no sample alignment.
    dst.copy_from_slice(unsafe { std::slice::from_raw_parts(data, dst.len()) });
    release(frames)?;
    Ok(dst)
}

fn channel_weights(mask_bit: u32) -> (f32, f32) {
    const CENTER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match mask_bit {
        0x0001 => (1.0, 0.0),       // FL
        0x0002 => (0.0, 1.0),       // FR
        0x0004 => (CENTER, CENTER), // FC
        0x0008 => (0.0, 0.0),       // LFE
        0x0010 => (0.5, 0.0),       // BL
        0x0020 => (0.0, 0.5),       // BR
        0x0040 => (CENTER, 0.0),    // FLC
        0x0080 => (0.0, CENTER),    // FRC
        0x0100 => (0.3536, 0.3536), // BC
        0x0200 => (0.5, 0.0),       // SL
        0x0400 => (0.0, 0.5),       // SR
        _ => (0.25, 0.25),
    }
}

fn default_channel_weights(channels: usize, idx: usize) -> (f32, f32) {
    const CENTER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match (channels, idx) {
        (_, 0) => (1.0, 0.0),
        (_, 1) => (0.0, 1.0),
        (3, 2) => (CENTER, CENTER),
        (4, 2) => (0.5, 0.0),
        (4, 3) => (0.0, 0.5),
        (6, 2) | (8, 2) => (CENTER, CENTER),
        (6, 3) | (8, 3) => (0.0, 0.0),
        (6, 4) | (8, 4) | (8, 6) => (0.5, 0.0),
        (6, 5) | (8, 5) | (8, 7) => (0.0, 0.5),
        _ if idx & 1 == 0 => (0.3536, 0.0),
        _ => (0.0, 0.3536),
    }
}

fn decode_sample_f32(src: &[u8], fmt: SampleFormat) -> f32 {
    match fmt {
        SampleFormat::Float32 => {
            f32::from_le_bytes([src[0], src[1], src[2], src[3]]).clamp(-1.0, 1.0)
        }
        SampleFormat::Pcm16 => f32::from(i16::from_le_bytes([src[0], src[1]])) / 32767.0,
        SampleFormat::Pcm24 => f32::from(i16::from_le_bytes([src[1], src[2]])) / 32767.0,
        SampleFormat::Pcm32 => f32::from(i16::from_le_bytes([src[2], src[3]])) / 32767.0,
    }
}

fn decode_capture_packet(bytes: &[u8], fmt: ValidatedWaveFormat, stereo: &mut Vec<i16>) {
    let sample = |src: &[u8]| match fmt.sample_format {
        SampleFormat::Float32 => {
            let value = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
            (value.clamp(-1.0, 1.0) * 32767.0) as i16
        }
        SampleFormat::Pcm16 => i16::from_le_bytes([src[0], src[1]]),
        SampleFormat::Pcm24 => i16::from_le_bytes([src[1], src[2]]),
        SampleFormat::Pcm32 => i16::from_le_bytes([src[2], src[3]]),
    };
    let stride = usize::from(fmt.bits_per_sample) / 8;
    stereo.clear();
    if fmt.channels <= 2 {
        for frame in bytes.chunks_exact(fmt.block_align) {
            let left = sample(frame);
            let right = if fmt.channels == 1 {
                left
            } else {
                sample(&frame[stride..])
            };
            stereo.extend_from_slice(&[left, right]);
        }
        return;
    }
    let use_mask = fmt.channel_mask.count_ones() as usize == fmt.channels;
    for frame in bytes.chunks_exact(fmt.block_align) {
        let mut left = 0.0f32;
        let mut right = 0.0f32;
        let mut mask = fmt.channel_mask;
        for ch in 0..fmt.channels {
            let (wl, wr) = if use_mask {
                let bit = mask & mask.wrapping_neg();
                mask ^= bit;
                channel_weights(bit)
            } else {
                default_channel_weights(fmt.channels, ch)
            };
            let s = decode_sample_f32(&frame[ch * stride..], fmt.sample_format);
            left += s * wl;
            right += s * wr;
        }
        stereo.push((left.clamp(-1.0, 1.0) * 32767.0) as i16);
        stereo.push((right.clamp(-1.0, 1.0) * 32767.0) as i16);
    }
}

#[derive(Default)]
struct ChunkTimestamps {
    last_end_us: u64,
}

impl ChunkTimestamps {
    fn next_base(&mut self, now_us: u64, total_stereo_frames: usize) -> u64 {
        let duration_us = (total_stereo_frames as u64 * 1_000_000) / u64::from(TARGET_SAMPLE_RATE);
        let start = now_us.saturating_sub(duration_us);
        let base = if self.last_end_us == 0 || start.saturating_sub(self.last_end_us) > 50_000 {
            start
        } else {
            start.max(self.last_end_us)
        };
        self.last_end_us = base.saturating_add(duration_us);
        base
    }
}

#[inline]
fn emit_audio_chunks<F>(pcm_i16: &[i16], base_timestamp_us: u64, callback: &mut F)
where
    F: FnMut(&[u8], u64),
{
    let total_stereo_samples = pcm_i16.len() / 2;
    if total_stereo_samples == 0 {
        return;
    }

    let even_len = total_stereo_samples * 2;
    let frames_per_chunk = MAX_AUDIO_CHUNK_I16 / 2;
    for (chunk_idx, chunk) in pcm_i16[..even_len].chunks(MAX_AUDIO_CHUNK_I16).enumerate() {
        let frame_offset = (chunk_idx * frames_per_chunk) as u64;
        let chunk_ts_us =
            base_timestamp_us + (frame_offset * 1_000_000) / u64::from(TARGET_SAMPLE_RATE);

        // SAFETY: `chunk` — непрерывный выровненный срез `i16`, преобразование в `&[u8]`
        // на Little-Endian x86_64 безопасно и имеет длину `chunk.len() * 2 <= MAX_AUDIO_CHUNK_BYTES`.
        let byte_slice = unsafe {
            std::slice::from_raw_parts(chunk.as_ptr() as *const u8, std::mem::size_of_val(chunk))
        };
        callback(byte_slice, chunk_ts_us);
    }
}

#[inline]
fn is_recoverable_wasapi_hresult(hr: HRESULT) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED
        || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
        || hr == HRESULT_ERROR_NOT_FOUND
        || hr == AUDCLNT_E_DEVICE_IN_USE
        || hr == AUDCLNT_E_RESOURCES_INVALIDATED
        || hr == AUDCLNT_E_UNSUPPORTED_FORMAT
        || hr == AUDCLNT_E_OUT_OF_ORDER
        || hr == AUDCLNT_E_ENDPOINT_CREATE_FAILED
        || hr == AUDCLNT_E_NOT_INITIALIZED
        || hr == AUDCLNT_E_NOT_STOPPED
        || hr == AUDCLNT_E_BUFFER_ERROR
        || hr == AUDCLNT_E_CPUUSAGE_EXCEEDED
        || hr == E_ACCESSDENIED
        || hr == RPC_E_DISCONNECTED
        || hr == HRESULT_RPC_S_SERVER_UNAVAILABLE
}

fn should_reject_default_device(explicit_id: bool, friendly_name: Option<&str>) -> bool {
    !explicit_id && friendly_name.is_some_and(crate::mic_output::is_virtual_cable_name)
}

pub(crate) fn read_default_output_id(
    enumerator: &IMMDeviceEnumerator,
) -> windows::core::Result<Option<String>> {
    // SAFETY: GetDefaultAudioEndpoint runs inside the caller's initialized MTA apartment.
    unsafe {
        match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            Ok(device) => device_id(&device).map(Some),
            Err(e) if e.code() == HRESULT_ERROR_NOT_FOUND => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn select_default_device(
    enumerator: &IMMDeviceEnumerator,
    source: CaptureSource,
) -> windows::core::Result<Option<(windows::Win32::Media::Audio::IMMDevice, String)>> {
    let mut error = None;
    for &(flow, role) in source.defaults() {
        // SAFETY: enumerator calls remain inside the capture thread's MTA apartment.
        match unsafe { enumerator.GetDefaultAudioEndpoint(flow, role) } {
            Ok(device) => {
                let name = crate::mic_output::read_device_friendly_name(&device);
                if should_reject_default_device(false, name.as_deref()) {
                    continue;
                }
                match device_id(&device) {
                    Ok(id) => return Ok(Some((device, id))),
                    Err(e) => error = Some(e),
                }
            }
            Err(e) if e.code() == HRESULT_ERROR_NOT_FOUND => continue,
            Err(e) => error = Some(e),
        }
    }
    error.map_or(Ok(None), Err)
}

fn default_device_id_for_source(
    enumerator: &IMMDeviceEnumerator,
    source: CaptureSource,
) -> windows::core::Result<Option<String>> {
    Ok(select_default_device(enumerator, source)?.map(|(_, id)| id))
}

fn wait_for_default_change(
    changed: &AtomicBool,
    running: &AtomicBool,
    active: &mut impl FnMut() -> bool,
    timeout: Duration,
) -> Result<(), SessionOutcome> {
    let start = Instant::now();
    loop {
        if !running.load(Ordering::Acquire) {
            return Err(SessionOutcome::Stopped);
        }
        if !active() {
            return Err(SessionOutcome::Paused);
        }
        if changed.swap(false, Ordering::AcqRel) || start.elapsed() >= timeout {
            return Ok(());
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
}

fn start_capture_stream<E>(
    ready: &AtomicBool,
    start: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    ready.store(false, Ordering::Release);
    start()?;
    ready.store(true, Ordering::Release);
    Ok(())
}

fn configure_capture<T, E>(
    first: T,
    events: bool,
    reopen: impl FnOnce() -> Result<T, E>,
    mut initialize: impl FnMut(&T, bool) -> Result<(), E>,
    register: impl FnOnce(&T) -> Result<(), E>,
) -> Result<(T, bool), E> {
    if !events {
        initialize(&first, false)?;
        return Ok((first, false));
    }
    if initialize(&first, true)
        .and_then(|_| register(&first))
        .is_ok()
    {
        return Ok((first, true));
    }
    drop(first);
    let next = reopen()?;
    initialize(&next, false)?;
    Ok((next, false))
}

#[test]
fn fresh_polling_client_after_event_setup_failure() {
    for fail_init in [true, false] {
        let mut calls = Vec::new();
        let (client, events) = configure_capture(
            1,
            true,
            || Ok(2),
            |client, events| {
                calls.push((*client, events));
                if fail_init && events {
                    Err(())
                } else {
                    Ok(())
                }
            },
            |_| {
                assert!(!fail_init);
                Err(())
            },
        )
        .unwrap();
        assert_eq!(calls, [(1, true), (2, false)]);
        assert_eq!((client, events), (2, false));
        let ready = AtomicBool::new(false);
        assert!(start_capture_stream(&ready, || Err(())).is_err());
        assert!(!ready.load(Ordering::Acquire));
        start_capture_stream(&ready, || Ok::<_, ()>(())).unwrap();
        assert!(ready.load(Ordering::Acquire));
    }
    assert!(configure_capture(1, true, || Err(()), |_, _| Ok(()), |_| Err(())).is_err());
}

enum SessionOutcome {
    Paused,
    Stopped,
    Reinitialize { reason: String, had_audio: bool },
    Fatal(Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureSource {
    SystemLoopback,
    Microphone,
}

impl CaptureSource {
    fn defaults(self) -> &'static [(EDataFlow, ERole)] {
        match self {
            Self::SystemLoopback => &[(eRender, eConsole), (eRender, eMultimedia)],
            Self::Microphone => &[
                (eCapture, eConsole),
                (eCapture, eCommunications),
                (eCapture, eMultimedia),
            ],
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::SystemLoopback => "WASAPI Loopback",
            Self::Microphone => "WASAPI Mic",
        }
    }

    const fn thread_name(self) -> &'static str {
        match self {
            Self::SystemLoopback => "audio-capture",
            Self::Microphone => "mic-capture",
        }
    }
}

use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl, DEVICE_STATE,
};
#[windows::core::implement(IMMNotificationClient)]
struct DeviceChanged {
    source: CaptureSource,
    changed: Arc<AtomicBool>,
}
impl IMMNotificationClient_Impl for DeviceChanged_Impl {
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        if self.source.defaults().contains(&(flow, role)) {
            self.changed.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &PCWSTR,
        _: &windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}
pub fn watch_output(
    enumerator: &IMMDeviceEnumerator,
) -> windows::core::Result<(Registration, Arc<AtomicBool>)> {
    let changed = Arc::new(AtomicBool::new(false));
    let sink: IMMNotificationClient = DeviceChanged {
        source: CaptureSource::SystemLoopback,
        changed: changed.clone(),
    }
    .into();
    // SAFETY: registration owns both COM references and unregisters on drop.
    unsafe {
        enumerator.RegisterEndpointNotificationCallback(&sink)?;
    }
    Ok((Registration(enumerator.clone(), sink), changed))
}
pub struct Registration(IMMDeviceEnumerator, IMMNotificationClient);
impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.UnregisterEndpointNotificationCallback(&self.1);
        }
    }
}
#[derive(Default, Clone)]
pub struct Devices {
    pub outputs: Vec<(String, String)>,
    pub inputs: Vec<(String, String)>,
}
impl Devices {
    pub fn enumerate() -> windows::core::Result<Self> {
        use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
        let _com = ComInitGuard::init_mta()?;
        // SAFETY: enumeration and property access stay in this COM apartment.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = |flow| -> windows::core::Result<Vec<_>> {
                let devices = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
                Ok((0..devices.GetCount()?)
                    .filter_map(|index| {
                        let device = devices.Item(index).ok()?;
                        Some((
                            device_id(&device).ok()?,
                            crate::mic_output::read_device_friendly_name(&device)?,
                        ))
                    })
                    .collect())
            };
            Ok(Self {
                outputs: list(eRender)?,
                inputs: list(eCapture)?,
            })
        }
    }
}

pub struct WasapiAudioCapture {
    ready: Arc<AtomicBool>,
    is_running: Arc<AtomicBool>,
    stop_signal: Option<Arc<EventHandleGuard>>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiAudioCapture {
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn wake(&self) {
        if let Some(handle) = &self.thread_handle {
            handle.thread().unpark();
        }
    }
    /// Запуск фонового потока захвата системного звука Windows
    pub fn start<F>(callback: F) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        Self::start_with_active_check(|| true, callback)
    }

    /// Запуск фонового потока захвата микрофона Windows (48 кГц стерео PCM16)
    pub fn start_microphone<A, F>(
        is_active: A,
        callback: F,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        A: FnMut() -> bool + Send + 'static,
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        Self::start_selected_microphone(None, is_active, callback)
    }
    pub fn start_selected_microphone<A, F>(
        id: Option<String>,
        is_active: A,
        callback: F,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        A: FnMut() -> bool + Send + 'static,
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        Self::start_internal(CaptureSource::Microphone, id, is_active, callback)
    }

    /// Запуск фонового потока захвата звука Windows с проверкой активности клиента.
    ///
    /// Пока клиент неактивен, устройство остаётся закрытым.
    pub fn start_with_active_check<A, F>(
        is_active: A,
        callback: F,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        A: FnMut() -> bool + Send + 'static,
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        Self::start_internal(CaptureSource::SystemLoopback, None, is_active, callback)
    }

    fn start_internal<A, F>(
        source: CaptureSource,
        id: Option<String>,
        mut is_active: A,
        mut callback: F,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        A: FnMut() -> bool + Send + 'static,
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_clone = Arc::clone(&is_running);
        let ready = Arc::new(AtomicBool::new(false));
        let thread_ready = ready.clone();
        let stop_signal = EventHandleGuard::create_manual_reset().map(Arc::new);
        let thread_stop = stop_signal.clone();

        let thread_handle = std::thread::Builder::new()
            .name(source.thread_name().into())
            .spawn(move || {
                let _com_guard = match ComInitGuard::init_mta() {
                    Ok(guard) => guard,
                    Err(e) => {
                        tracing::warn!(%e, "WASAPI capture COM initialization failed");
                        return;
                    }
                };

                if let Err(e) = Self::run_capture_loop(
                    source,
                    id.as_deref(),
                    &is_running_clone,
                    &thread_ready,
                    thread_stop.as_deref(),
                    &mut is_active,
                    &mut callback,
                ) {
                    tracing::warn!(
                        "Цикл захвата {} завершен с ошибкой: {:?}",
                        source.label(),
                        e
                    );
                }
            })?;

        Ok(Self {
            ready,
            is_running,
            stop_signal,
            thread_handle: Some(thread_handle),
        })
    }

    fn run_capture_loop<A, F>(
        source: CaptureSource,
        id: Option<&str>,
        is_running: &AtomicBool,
        ready: &AtomicBool,
        stop_signal: Option<&EventHandleGuard>,
        is_active: &mut A,
        callback: &mut F,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        A: FnMut() -> bool,
        F: FnMut(&[u8], u64),
    {
        let mut stereo_i16_buf: Vec<i16> = Vec::with_capacity(8192);
        let mut resampled_i16_buf: Vec<i16> = Vec::with_capacity(8192);
        let start_instant = Instant::now();
        let mut backoff_ms = INITIAL_REINIT_BACKOFF_MS;

        while is_running.load(Ordering::Relaxed) {
            if !is_active() {
                std::thread::park_timeout(Duration::from_millis(25));
                continue;
            }
            let outcome = Self::capture_wasapi_session(
                source,
                id,
                is_running,
                ready,
                stop_signal,
                start_instant,
                &mut stereo_i16_buf,
                &mut resampled_i16_buf,
                is_active,
                callback,
            );
            ready.store(false, Ordering::Release);
            match outcome {
                SessionOutcome::Stopped => break,
                SessionOutcome::Paused => backoff_ms = INITIAL_REINIT_BACKOFF_MS,
                SessionOutcome::Reinitialize { reason, had_audio } => {
                    if had_audio {
                        backoff_ms = INITIAL_REINIT_BACKOFF_MS;
                    }
                    tracing::warn!(
                        "{} переинициализация через {} мс ({})",
                        source.label(),
                        backoff_ms,
                        reason
                    );

                    let mut slept = 0u64;
                    while slept < backoff_ms && is_running.load(Ordering::Relaxed) {
                        if !is_active() {
                            backoff_ms = INITIAL_REINIT_BACKOFF_MS;
                            break;
                        }
                        let step = (backoff_ms - slept).min(50);
                        std::thread::park_timeout(Duration::from_millis(step));
                        slept += step;
                    }
                    backoff_ms = (backoff_ms * 2).min(MAX_REINIT_BACKOFF_MS);
                }
                SessionOutcome::Fatal(err) => return Err(err),
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_wasapi_session<A, F>(
        source: CaptureSource,
        id: Option<&str>,
        is_running: &AtomicBool,
        ready: &AtomicBool,
        stop_signal: Option<&EventHandleGuard>,
        start_instant: Instant,
        stereo_i16_buf: &mut Vec<i16>,
        resampled_i16_buf: &mut Vec<i16>,
        is_active: &mut A,
        callback: &mut F,
    ) -> SessionOutcome
    where
        A: FnMut() -> bool,
        F: FnMut(&[u8], u64),
    {
        // SAFETY: Все COM/WASAPI вызовы выполняются в потоке с инициализированным MTA-апартаментом.
        unsafe {
            // Объявляем event_guard до audio_client, чтобы IAudioClient освободился раньше CloseHandle.
            let event_guard = EventHandleGuard::create_auto_reset();

            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(v) => v,
                    Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                        return SessionOutcome::Reinitialize {
                            reason: format!("MMDeviceEnumerator: {:?}", e.code()),
                            had_audio: false,
                        };
                    }
                    Err(e) => return SessionOutcome::Fatal(Box::new(e)),
                };

            let changed = Arc::new(AtomicBool::new(false));
            let sink: IMMNotificationClient = DeviceChanged {
                source,
                changed: changed.clone(),
            }
            .into();
            let _registration = match enumerator.RegisterEndpointNotificationCallback(&sink) {
                Ok(()) => Some(Registration(enumerator.clone(), sink)),
                Err(e) => {
                    tracing::warn!(%e, "audio endpoint notification registration failed");
                    None
                }
            };
            let (device, active_device_id) = match id {
                Some(explicit_id) => {
                    let device =
                        match enumerator.GetDevice(&windows::core::HSTRING::from(explicit_id)) {
                            Ok(d) => d,
                            Err(e) => {
                                return SessionOutcome::Reinitialize {
                                    reason: format!("GetDevice: {:?}", e.code()),
                                    had_audio: false,
                                };
                            }
                        };
                    (device, explicit_id.to_string())
                }
                None => {
                    let mut waiting = false;
                    let timeout = Duration::from_secs(if _registration.is_some() { 30 } else { 2 });
                    loop {
                        match select_default_device(&enumerator, source) {
                            Ok(Some(pair)) => break pair,
                            Ok(None) => {
                                if !waiting {
                                    tracing::warn!("{} suspended until a non-cable default endpoint is available", source.label());
                                    waiting = true;
                                }
                                if let Err(outcome) = wait_for_default_change(
                                    &changed, is_running, is_active, timeout,
                                ) {
                                    return outcome;
                                }
                            }
                            Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                                return SessionOutcome::Reinitialize {
                                    reason: format!("GetDefaultAudioEndpoint: {:?}", e.code()),
                                    had_audio: false,
                                }
                            }
                            Err(e) => return SessionOutcome::Fatal(Box::new(e)),
                        }
                    }
                }
            };

            let audio_client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("device.Activate: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
            };

            let pwfx_ptr = match audio_client.GetMixFormat() {
                Ok(p) => p,
                Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("GetMixFormat: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
            };
            let _wfx_guard = CoTaskMemGuard(pwfx_ptr as *mut std::ffi::c_void);

            let fmt = match validate_wave_format(pwfx_ptr) {
                Ok(f) => f,
                Err(msg) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("validate_wave_format: {msg}"),
                        had_audio: false,
                    };
                }
            };

            tracing::info!(
                "{}: устройство аудио подключено ({} Гц, {} каналов, {} бит, align={}, {:?})",
                source.label(),
                fmt.sample_rate,
                fmt.channels,
                fmt.bits_per_sample,
                fmt.block_align,
                fmt.sample_format
            );

            // Буфер на 20 мс (200 000 сотен наносекунд = 20 мс)
            let buffer_duration = 200_000i64;
            let base_flags = match source {
                CaptureSource::SystemLoopback => AUDCLNT_STREAMFLAGS_LOOPBACK,
                CaptureSource::Microphone => 0,
            };
            let (audio_client, event_enabled) = match configure_capture(
                audio_client,
                event_guard.is_some(),
                || device.Activate(CLSCTX_ALL, None),
                |client, events| {
                    let flags = if events {
                        base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    } else {
                        base_flags
                    };
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        buffer_duration,
                        0,
                        pwfx_ptr,
                        None,
                    )
                },
                |client| match &event_guard {
                    Some(ev) => client.SetEventHandle(ev.0),
                    None => Ok(()),
                },
            ) {
                Ok(pair) => pair,
                Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("audio_client.Initialize: {:?}", e.code()),
                        had_audio: false,
                    }
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
            };
            drop(_wfx_guard);

            let capture_client: IAudioCaptureClient = match audio_client.GetService() {
                Ok(c) => c,
                Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("GetService: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
            };

            let buffer_frames = match audio_client.GetBufferSize() {
                Ok(n) => n as usize,
                Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("GetBufferSize: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
            };
            let Some(buffer_bytes) = buffer_frames.checked_mul(fmt.block_align) else {
                return SessionOutcome::Reinitialize {
                    reason: "WASAPI capture buffer size overflow".into(),
                    had_audio: false,
                };
            };
            let mut scratch = Vec::new();
            if let Err(e) = scratch.try_reserve_exact(buffer_bytes) {
                return SessionOutcome::Fatal(Box::new(e));
            }
            scratch.resize(buffer_bytes, 0);

            if !is_running.load(Ordering::Acquire) {
                return SessionOutcome::Stopped;
            }
            if id.is_none() && changed.swap(false, Ordering::AcqRel) {
                let current_id = default_device_id_for_source(&enumerator, source);
                if !matches!(current_id, Ok(Some(ref current)) if current == &active_device_id) {
                    return SessionOutcome::Reinitialize {
                        reason: "default endpoint changed before start".into(),
                        had_audio: false,
                    };
                }
            }

            if let Err(e) = start_capture_stream(ready, || audio_client.Start()) {
                if is_recoverable_wasapi_hresult(e.code()) {
                    return SessionOutcome::Reinitialize {
                        reason: format!("audio_client.Start: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                return SessionOutcome::Fatal(Box::new(e));
            }

            let _timer = (!event_enabled).then(|| core_transport::ScopedTimerPeriod::set(1));
            let _mmcss = MmcssGuard::enter("Audio");
            let session_started = Instant::now();

            tracing::info!(
                "{} захват звука успешно запущен (event_driven={})!",
                source.label(),
                event_enabled
            );

            let mut resampler = LinearStereoResampler::new(fmt.sample_rate);
            let mut timestamps = ChunkTimestamps::default();
            let mut had_audio = false;

            while is_running.load(Ordering::Relaxed) {
                let wait_outcome = if event_enabled {
                    match (&event_guard, stop_signal) {
                        (Some(ev), Some(stop)) => ev.wait_with_stop(stop, 50),
                        (Some(ev), None) => ev.wait_timeout(Duration::from_millis(50)),
                        (None, Some(stop)) => match stop.wait_timeout(Duration::from_millis(5)) {
                            WaitOutcome::AudioReady => WaitOutcome::StopRequested,
                            other => other,
                        },
                        (None, None) => {
                            std::thread::sleep(Duration::from_millis(5));
                            WaitOutcome::Timeout
                        }
                    }
                } else if let Some(stop) = stop_signal {
                    match stop.wait_timeout(Duration::from_millis(5)) {
                        WaitOutcome::AudioReady => WaitOutcome::StopRequested,
                        other => other,
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                    WaitOutcome::Timeout
                };

                match wait_outcome {
                    WaitOutcome::StopRequested => {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Stopped;
                    }
                    WaitOutcome::Failed => {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Reinitialize {
                            reason: "WASAPI wait handle failed".into(),
                            had_audio: had_audio
                                || session_started.elapsed() >= STABLE_SESSION_DURATION,
                        };
                    }
                    WaitOutcome::AudioReady | WaitOutcome::Timeout => {}
                }

                if !is_running.load(Ordering::Acquire) {
                    let _ = audio_client.Stop();
                    return SessionOutcome::Stopped;
                }
                if !is_active() {
                    let _ = audio_client.Stop();
                    return SessionOutcome::Paused;
                }
                if id.is_none() && changed.swap(false, Ordering::AcqRel) {
                    let current_id = default_device_id_for_source(&enumerator, source);
                    if !matches!(current_id, Ok(Some(ref current)) if current == &active_device_id)
                    {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Reinitialize {
                            reason: "default device changed".into(),
                            had_audio: had_audio
                                || session_started.elapsed() >= STABLE_SESSION_DURATION,
                        };
                    }
                }

                let mut packet_size = match capture_client.GetNextPacketSize() {
                    Ok(sz) => sz,
                    Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Reinitialize {
                            reason: format!("GetNextPacketSize: {:?}", e.code()),
                            had_audio: had_audio
                                || session_started.elapsed() >= STABLE_SESSION_DURATION,
                        };
                    }
                    Err(e) => {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Fatal(Box::new(e));
                    }
                };

                while packet_size > 0 && is_running.load(Ordering::Relaxed) {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut frames_available = 0u32;
                    let mut flags = 0u32;

                    if let Err(e) = capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut frames_available,
                        &mut flags,
                        None,
                        None,
                    ) {
                        let _ = audio_client.Stop();
                        let stable =
                            had_audio || session_started.elapsed() >= STABLE_SESSION_DURATION;
                        if is_recoverable_wasapi_hresult(e.code()) {
                            return SessionOutcome::Reinitialize {
                                reason: format!("GetBuffer: {:?}", e.code()),
                                had_audio: stable,
                            };
                        }
                        return SessionOutcome::Fatal(Box::new(e));
                    }

                    // SAFETY: The validated mix format describes this packet. Only copy
                    // the bytes before releasing it on this capture thread.
                    let packet = match copy_capture_packet(
                        &mut scratch,
                        fmt.block_align,
                        data_ptr,
                        frames_available,
                        flags,
                        |frames| capture_client.ReleaseBuffer(frames),
                    ) {
                        Ok(_) if frames_available == 0 => break,
                        Ok(bytes) => bytes,
                        Err(e) => {
                            let _ = audio_client.Stop();
                            let stable =
                                had_audio || session_started.elapsed() >= STABLE_SESSION_DURATION;
                            if is_recoverable_wasapi_hresult(e.code()) {
                                return SessionOutcome::Reinitialize {
                                    reason: format!("ReleaseBuffer: {:?}", e.code()),
                                    had_audio: stable,
                                };
                            }
                            return SessionOutcome::Fatal(Box::new(e));
                        }
                    };
                    if !packet.is_empty() {
                        had_audio = true;
                        decode_capture_packet(packet, fmt, stereo_i16_buf);
                        if is_running.load(Ordering::Acquire) {
                            let now_us = start_instant.elapsed().as_micros() as u64;
                            let pcm = if fmt.sample_rate == TARGET_SAMPLE_RATE {
                                stereo_i16_buf.as_slice()
                            } else {
                                resampler.resample_into(stereo_i16_buf, resampled_i16_buf);
                                resampled_i16_buf.as_slice()
                            };
                            let base_ts = timestamps.next_base(now_us, pcm.len() / 2);
                            emit_audio_chunks(pcm, base_ts, callback);
                        }
                    }

                    packet_size = match capture_client.GetNextPacketSize() {
                        Ok(sz) => sz,
                        Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                            let _ = audio_client.Stop();
                            return SessionOutcome::Reinitialize {
                                reason: format!("GetNextPacketSize(loop): {:?}", e.code()),
                                had_audio: had_audio
                                    || session_started.elapsed() >= STABLE_SESSION_DURATION,
                            };
                        }
                        Err(e) => {
                            let _ = audio_client.Stop();
                            return SessionOutcome::Fatal(Box::new(e));
                        }
                    };
                }
            }

            let _ = audio_client.Stop();
            SessionOutcome::Stopped
        }
    }
}

impl Drop for WasapiAudioCapture {
    fn drop(&mut self) {
        self.is_running.store(false, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        if let Some(stop) = &self.stop_signal {
            stop.signal();
        }
        if let Some(handle) = self.thread_handle.take() {
            handle.thread().unpark();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_guards_balance_nested_initialization_during_unwind() {
        use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

        std::thread::spawn(|| {
            let outer = ComInitGuard::init_mta().unwrap();
            let inner = ComInitGuard::init_mta().unwrap();
            let result = std::panic::catch_unwind(move || {
                let _guards = (inner, outer);
                panic!("interrupted audio thread");
            });
            assert!(result.is_err());
            // SAFETY: This fresh test thread can enter STA only after both MTA calls were balanced.
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
                CoUninitialize();
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn missing_endpoint_wait_is_interruptible_and_consumes_changes() {
        let changed = AtomicBool::new(true);
        let running = AtomicBool::new(true);
        let timeout = Duration::from_secs(1);
        assert!(wait_for_default_change(&changed, &running, &mut || true, timeout).is_ok());
        assert!(!changed.load(Ordering::Relaxed));
        assert!(matches!(
            wait_for_default_change(&changed, &running, &mut || false, timeout),
            Err(SessionOutcome::Paused)
        ));
        running.store(false, Ordering::Release);
        assert!(matches!(
            wait_for_default_change(&changed, &running, &mut || true, timeout),
            Err(SessionOutcome::Stopped)
        ));
    }

    #[test]
    fn output_listener_tracks_default_render_candidates() {
        let changed = Arc::new(AtomicBool::new(false));
        let sink: IMMNotificationClient = DeviceChanged {
            source: CaptureSource::SystemLoopback,
            changed: changed.clone(),
        }
        .into();
        for (flow, role, expected) in [
            (eCapture, eConsole, false),
            (eRender, eCommunications, false),
            (eRender, eMultimedia, true),
            (eRender, eConsole, true),
        ] {
            // SAFETY: Invoke only this local sink. A null ID denotes no default device.
            unsafe { sink.OnDefaultDeviceChanged(flow, role, PCWSTR::null()) }.unwrap();
            assert_eq!(changed.swap(false, Ordering::AcqRel), expected);
        }
    }

    #[test]
    fn render_initializes_only_requested_frames_and_releases_once() {
        use std::cell::Cell;
        use std::mem::MaybeUninit;
        let mut memory = [MaybeUninit::uninit(); 10];
        memory[0].write(0x55_u8);
        memory[9].write(0x55);
        let released = Cell::new(None);
        // SAFETY: The mock exposes exactly eight writable bytes between two sentinels.
        unsafe {
            write_render_packet(
                2,
                4,
                |frames| {
                    assert_eq!(frames, 2);
                    Ok(memory[1..].as_mut_ptr().cast())
                },
                |frames| {
                    assert_eq!(released.replace(Some(frames)), None);
                    Ok(())
                },
                |dst| {
                    assert_eq!(released.get(), None);
                    assert_eq!(dst, [0; 8]);
                    dst[0] = 17;
                },
            )
            .unwrap();
            assert_eq!(released.get(), Some(2));
            assert_eq!(
                memory.map(|byte| byte.assume_init()),
                [0x55, 17, 0, 0, 0, 0, 0, 0, 0, 0x55]
            );
        }
    }

    #[test]
    fn render_skips_empty_packets_and_does_not_retry_failed_release() {
        use std::cell::Cell;
        let mut bytes = [0_u8; 4];
        let releases = Cell::new(0);
        // SAFETY: Only the final call returns a packet, backed by four writable bytes.
        unsafe {
            write_render_packet(
                0,
                4,
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!(),
            )
            .unwrap();
            assert!(write_render_packet(
                2,
                usize::MAX,
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!()
            )
            .is_err());
            assert!(write_render_packet(
                1,
                4,
                |_| Err(AUDCLNT_E_DEVICE_INVALIDATED.into()),
                |_| unreachable!(),
                |_| unreachable!()
            )
            .is_err());
            let failed = write_render_packet(
                1,
                4,
                |_| Ok(bytes.as_mut_ptr()),
                |frames| {
                    releases.set(releases.get() + 1);
                    assert_eq!(frames, 1);
                    Err(AUDCLNT_E_DEVICE_INVALIDATED.into())
                },
                |_| {},
            );
            assert_eq!(failed.unwrap_err().code(), AUDCLNT_E_DEVICE_INVALIDATED);
        }
        assert_eq!(releases.get(), 1);
    }

    #[test]
    fn render_discards_unfinished_packet_on_unwind() {
        use std::cell::Cell;
        let released = Cell::new(None);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut bytes = [0_u8; 4];
            // SAFETY: The packet stays valid until the guard runs during unwinding.
            unsafe {
                write_render_packet(
                    1,
                    4,
                    |_| Ok(bytes.as_mut_ptr()),
                    |frames| {
                        released.set(Some(frames));
                        Ok(())
                    },
                    |_| panic!("interrupted render"),
                )
                .unwrap();
            }
        }));
        assert!(result.is_err());
        assert_eq!(released.get(), Some(0));
    }

    #[test]
    fn capture_releases_source_before_decoding_and_emitting() {
        let mut source = [0, 0x34, 0x12, 0xff, 0xff, 1, 0, 2, 0];
        let data = source[1..].as_mut_ptr();
        let mut scratch = [0; 8];
        let mut releases = Vec::new();
        // SAFETY: Eight readable bytes after the prefix, invalidated by the mock release.
        let bytes = unsafe {
            copy_capture_packet(&mut scratch, 4, data, 2, 0, |n| {
                releases.push(n);
                data.write_bytes(0, 8);
                Ok(())
            })
        }
        .unwrap();
        let fmt = ValidatedWaveFormat {
            sample_rate: TARGET_SAMPLE_RATE,
            channels: 2,
            block_align: 4,
            bits_per_sample: 16,
            sample_format: SampleFormat::Pcm16,
            channel_mask: 0,
        };
        let mut stereo = Vec::new();
        decode_capture_packet(bytes, fmt, &mut stereo);
        assert_eq!(stereo, [0x1234, -1, 1, 2]);
        let mut emitted = false;
        emit_audio_chunks(&stereo, 0, &mut |data, _| {
            assert_eq!(releases, [2]);
            assert_eq!(data, bytes);
            emitted = true;
        });
        assert!(emitted);
    }

    #[test]
    fn capture_skips_empty_and_releases_silent_or_invalid_packets_once() {
        let src = [42_u8; 8];
        let mut dst = [0; 4];
        let mut releases = Vec::new();
        for (frames, flags) in [(0, 0), (1, AUDCLNT_BUFFERFLAGS_SILENT_FLAG), (2, 0)] {
            // SAFETY: src covers the largest packet, even when dst is too small.
            let packet = unsafe {
                copy_capture_packet(&mut dst, 4, src.as_ptr(), frames, flags, |n| {
                    releases.push(n);
                    Ok(())
                })
            };
            if frames == 2 {
                assert_eq!(
                    packet.unwrap_err().code(),
                    windows::Win32::Foundation::E_UNEXPECTED
                );
            } else {
                assert!(packet.unwrap().is_empty());
            }
        }
        assert_eq!(releases, [1, 2]);
        assert_eq!(dst, [0; 4]);
        // SAFETY: src contains a full stereo frame.
        let failed = unsafe {
            copy_capture_packet(&mut dst, 4, src.as_ptr(), 1, 0, |_| {
                Err(AUDCLNT_E_DEVICE_INVALIDATED.into())
            })
        };
        assert_eq!(failed.unwrap_err().code(), AUDCLNT_E_DEVICE_INVALIDATED);
    }

    #[test]
    fn capture_decodes_packed_pcm_and_float_at_byte_offsets() {
        for (sample_format, channels, bytes, expected) in [
            (
                SampleFormat::Pcm24,
                1,
                &[0x80, 0xff, 0x80, 0x7f][..],
                [0x7f80, 0x7f80],
            ),
            (
                SampleFormat::Pcm32,
                2,
                &[0, 1, 2, 0, 0x80, 0, 1, 0x34, 0x12],
                [i16::MIN, 0x1234],
            ),
            (
                SampleFormat::Float32,
                3,
                &[0, 0, 0, 0, 0x40, 0, 0, 0x80, 0xbf, 0, 0, 0, 0],
                [32767, -32767],
            ),
        ] {
            let block_align = bytes.len() - 1;
            let fmt = ValidatedWaveFormat {
                sample_rate: TARGET_SAMPLE_RATE,
                channels,
                block_align,
                bits_per_sample: (block_align / channels * 8) as u16,
                sample_format,
                channel_mask: 0,
            };
            let mut stereo = vec![1, 2];
            decode_capture_packet(&bytes[1..], fmt, &mut stereo);
            assert_eq!(stereo, expected);
        }
    }

    #[test]
    fn test_validate_wave_format_rejects_short_extensible_cb_size() {
        let mut ext = WAVEFORMATEXTENSIBLE::default();
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE_TAG;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 32;
        ext.Format.nBlockAlign = 8;
        ext.Format.cbSize = 10; // < 22
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID;

        let res = validate_wave_format(&ext.Format as *const WAVEFORMATEX);
        assert!(res.is_err());
    }

    #[test]
    fn test_validate_wave_format_accepts_valid_extensible_and_rejects_bad_subformat() {
        let mut ext = WAVEFORMATEXTENSIBLE::default();
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE_TAG;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 44_100;
        ext.Format.wBitsPerSample = 32;
        ext.Format.nBlockAlign = 8;
        ext.Format.cbSize = 22;
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID;

        let ok = validate_wave_format(&ext.Format as *const WAVEFORMATEX).expect("valid float");
        assert_eq!(ok.sample_rate, 44_100);
        assert_eq!(ok.sample_format, SampleFormat::Float32);

        // Меняем SubFormat на произвольный GUID — должен быть отклонён.
        ext.SubFormat = GUID::from_u128(0x11111111_2222_3333_4444_555555555555);
        assert!(validate_wave_format(&ext.Format as *const WAVEFORMATEX).is_err());

        // Проверяем валидный PCM 16-bit и неверный block_align
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_PCM_GUID;
        ext.Format.wBitsPerSample = 16;
        ext.Format.nBlockAlign = 4;
        assert_eq!(
            validate_wave_format(&ext.Format as *const WAVEFORMATEX)
                .expect("valid pcm16")
                .sample_format,
            SampleFormat::Pcm16
        );

        ext.Format.nBlockAlign = 0;
        assert!(validate_wave_format(&ext.Format as *const WAVEFORMATEX).is_err());
    }

    #[test]
    fn test_resampler_and_chunking_limits() {
        let mut resampler = LinearStereoResampler::new(96_000);
        // 960 стерео-сэмплов при 96 кГц -> ~480 стерео-сэмплов при 48 кГц (1920 байт)
        let mut input = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let v = (i * 10) as i16;
            input.push(v);
            input.push(-v);
        }
        let mut out = Vec::with_capacity(2048);
        resampler.resample_into(&input, &mut out);
        assert_eq!(out.len(), 480 * 2);

        let mut chunk_sizes = Vec::new();
        emit_audio_chunks(&out, 10_000, &mut |bytes, _ts| {
            assert!(bytes.len() <= MAX_AUDIO_CHUNK_BYTES);
            assert_eq!(bytes.len() % 4, 0);
            chunk_sizes.push(bytes.len());
        });
        assert_eq!(chunk_sizes, vec![1920]);
    }

    #[test]
    fn test_validate_wave_format_supports_pcm24_pcm32_and_rejects_bad_rates() {
        for (bits, expected) in [(24u16, SampleFormat::Pcm24), (32, SampleFormat::Pcm32)] {
            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM_TAG,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 2 * u32::from(bits / 8),
                nBlockAlign: 2 * (bits / 8),
                wBitsPerSample: bits,
                cbSize: 0,
            };
            let parsed = validate_wave_format(&wfx as *const WAVEFORMATEX).unwrap();
            assert_eq!(parsed.sample_format, expected);
        }
        for bad_rate in [0u32, 7_999, 384_001] {
            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM_TAG,
                nChannels: 2,
                nSamplesPerSec: bad_rate,
                nAvgBytesPerSec: bad_rate.saturating_mul(4),
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            assert!(validate_wave_format(&wfx as *const WAVEFORMATEX).is_err());
        }
    }

    #[test]
    fn test_is_recoverable_wasapi_hresult_covers_transient_codes() {
        for hr in [
            AUDCLNT_E_DEVICE_INVALIDATED,
            AUDCLNT_E_SERVICE_NOT_RUNNING,
            HRESULT_ERROR_NOT_FOUND,
            AUDCLNT_E_DEVICE_IN_USE,
            AUDCLNT_E_RESOURCES_INVALIDATED,
            AUDCLNT_E_UNSUPPORTED_FORMAT,
            AUDCLNT_E_OUT_OF_ORDER,
            AUDCLNT_E_ENDPOINT_CREATE_FAILED,
            AUDCLNT_E_NOT_INITIALIZED,
            AUDCLNT_E_NOT_STOPPED,
            AUDCLNT_E_BUFFER_ERROR,
            AUDCLNT_E_CPUUSAGE_EXCEEDED,
            E_ACCESSDENIED,
            RPC_E_DISCONNECTED,
            HRESULT_RPC_S_SERVER_UNAVAILABLE,
        ] {
            assert!(
                is_recoverable_wasapi_hresult(hr),
                "expected recoverable: {hr:?}"
            );
        }
        assert!(!is_recoverable_wasapi_hresult(
            windows::Win32::Foundation::E_INVALIDARG
        ));
    }

    #[test]
    fn test_should_reject_default_virtual_cable_unless_explicit() {
        assert!(should_reject_default_device(
            false,
            Some("CABLE Input (VB-Audio Virtual Cable)")
        ));
        assert!(should_reject_default_device(
            false,
            Some("CABLE Output (VB-Audio Virtual Cable)")
        ));
        assert!(!should_reject_default_device(
            true,
            Some("CABLE Output (VB-Audio Virtual Cable)")
        ));
        assert!(!should_reject_default_device(
            false,
            Some("Speakers (Realtek)")
        ));
        assert!(!should_reject_default_device(false, None));
    }

    #[test]
    fn test_multichannel_downmix_preserves_center_and_surround() {
        // 5.1 layout: FL, FR, FC, LFE, BL, BR
        let fmt = ValidatedWaveFormat {
            sample_rate: TARGET_SAMPLE_RATE,
            channels: 6,
            block_align: 24,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float32,
            channel_mask: 0x003F,
        };
        let mut frame = Vec::with_capacity(24);
        for sample in [0.0f32, 0.0, 0.5, 1.0, 0.4, 0.2] {
            frame.extend_from_slice(&sample.to_le_bytes());
        }
        let mut stereo = Vec::new();
        decode_capture_packet(&frame, fmt, &mut stereo);
        assert_eq!(stereo.len(), 2);
        let expected_l = ((0.5 * std::f32::consts::FRAC_1_SQRT_2 + 0.2) * 32767.0) as i16;
        let expected_r = ((0.5 * std::f32::consts::FRAC_1_SQRT_2 + 0.1) * 32767.0) as i16;
        assert!((stereo[0] - expected_l).abs() <= 1);
        assert!((stereo[1] - expected_r).abs() <= 1);
    }

    #[test]
    fn test_downsampler_attenuates_nyquist_and_is_chunk_invariant() {
        let mut full = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let v = if i % 2 == 0 { 12_000i16 } else { -12_000i16 };
            full.extend_from_slice(&[v, -v]);
        }
        let mut whole = Vec::new();
        LinearStereoResampler::new(96_000).resample_into(&full, &mut whole);
        assert_eq!(whole.len(), 480 * 2);
        assert!(whole.iter().all(|&s| s == 0));

        let mut ramp = Vec::with_capacity(192 * 2);
        for i in 0..192 {
            let v = (i * 50) as i16;
            ramp.extend_from_slice(&[v, -v]);
        }
        let mut res_whole = Vec::new();
        LinearStereoResampler::new(96_000).resample_into(&ramp, &mut res_whole);
        let mut chunked = LinearStereoResampler::new(96_000);
        let mut res_chunked = Vec::new();
        let mut tmp = Vec::new();
        for chunk in ramp.chunks(6) {
            chunked.resample_into(chunk, &mut tmp);
            res_chunked.extend_from_slice(&tmp);
        }
        assert_eq!(res_whole, res_chunked);
    }

    #[test]
    fn test_chunk_timestamps_monotonic_and_not_future() {
        let mut ts = ChunkTimestamps::default();
        let first = ts.next_base(20_000, 480);
        assert_eq!(first, 10_000);
        let second = ts.next_base(20_100, 480);
        assert_eq!(second, 20_000);
        let after_silence = ts.next_base(120_000, 480);
        assert_eq!(after_silence, 110_000);
    }

    #[test]
    fn test_event_wait_and_stop_signal() {
        let audio = EventHandleGuard::create_auto_reset().unwrap();
        let stop = EventHandleGuard::create_manual_reset().unwrap();
        assert_eq!(audio.wait_with_stop(&stop, 1), WaitOutcome::Timeout);
        audio.signal();
        assert_eq!(audio.wait_with_stop(&stop, 50), WaitOutcome::AudioReady);
        stop.signal();
        assert_eq!(audio.wait_with_stop(&stop, 50), WaitOutcome::StopRequested);
        assert_eq!(
            stop.wait_timeout(Duration::from_millis(50)),
            WaitOutcome::AudioReady
        );
    }
}
