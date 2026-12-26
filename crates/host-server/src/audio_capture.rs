//! # Windows WASAPI System Audio Loopback Capture
//!
//! Захватывает весь системный звук хоста (игры, браузер, системные звуки)
//! напрямую из аудиовыхода Windows через WASAPI Loopback без сторонних виртуальных кабелей.
//! Преобразует аудио в компактный 16-битный PCM стерео поток (48 кГц) с ультранизкой задержкой (~5-10 мс).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::WaitForSingleObject;

const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Максимальный размер полезной нагрузки аудио-чанка (кратен 4 байтам = 340 стерео-сэмплов i16),
/// гарантированно помещается в MTU 1380 Б (`DatagramHeader` + payload) и в клиентский буфер 2048 Б.
const MAX_AUDIO_CHUNK_BYTES: usize = 1360;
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

const HRESULT_ERROR_NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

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

struct EventHandleGuard(HANDLE);

pub struct RenderStream {
    render: IAudioRenderClient,
    client: IAudioClient,
    event: Option<EventHandleGuard>,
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
            event.wait();
        } else {
            std::thread::sleep(Duration::from_millis(5));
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
                    let fmt = if mix { parse(ptr)? } else { canonical };
                    let block_align = usize::from((*ptr).nBlockAlign);
                    let render = client.GetService()?;
                    return Ok((
                        Self {
                            render,
                            client,
                            event,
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

impl EventHandleGuard {
    fn wait(&self) {
        // SAFETY: the guard owns this event for the entire wait.
        unsafe {
            let _ = WaitForSingleObject(self.0, 40);
        }
    }

    fn attach(&self, client: &IAudioClient) -> windows::core::Result<()> {
        // SAFETY: the client is initialized with EVENTCALLBACK and dropped before the guard.
        unsafe { client.SetEventHandle(self.0) }
    }

    fn create_auto_reset() -> Option<Self> {
        // Объявляем Win32 `CreateEventW` напрямую (в `windows` crate оно закрыто фичей `Win32_Security`
        // из-за типа `SECURITY_ATTRIBUTES`, хотя здесь передаётся `NULL`).
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateEventW(
                lp_event_attributes: *const std::ffi::c_void,
                b_manual_reset: i32,
                b_initial_state: i32,
                lp_name: *const u16,
            ) -> *mut std::ffi::c_void;
        }

        // SAFETY: Передаём null-атрибуты безопасности и имя, `bManualReset=0` (auto-reset), `bInitialState=0`.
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

    if sample_rate == 0 {
        return Err("Некорректная частота дискретизации nSamplesPerSec == 0".into());
    }
    if channels_u16 == 0 {
        return Err("Некорректное число каналов nChannels == 0".into());
    }
    if block_align_u16 == 0 {
        return Err("Некорректное выравнивание блока nBlockAlign == 0".into());
    }

    let min_extensible_cb_size =
        (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16;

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
    })
}

/// Поточный zero-allocation ресемплер стерео i16 PCM (линейная интерполяция в 48 кГц).
struct LinearStereoResampler {
    src_rate: u32,
    step: f64,
    pos: f64,
    prev_frame: [i16; 2],
    has_prev: bool,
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
    for frame in bytes.chunks_exact(fmt.block_align) {
        let left = sample(frame);
        let right = if fmt.channels == 1 {
            left
        } else {
            sample(&frame[stride..])
        };
        stereo.extend_from_slice(&[left, right]);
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
        if match self.source {
            CaptureSource::SystemLoopback => flow == eRender && role == eConsole,
            CaptureSource::Microphone => {
                flow == eCapture && (role == eCommunications || role == eConsole)
            }
        } {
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
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiAudioCapture {
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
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
            thread_handle: Some(thread_handle),
        })
    }

    fn run_capture_loop<A, F>(
        source: CaptureSource,
        id: Option<&str>,
        is_running: &AtomicBool,
        ready: &AtomicBool,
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
                std::thread::park_timeout(Duration::from_millis(80));
                continue;
            }
            let outcome = Self::capture_wasapi_session(
                source,
                id,
                is_running,
                ready,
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
                        let step = (backoff_ms - slept).min(50);
                        std::thread::sleep(Duration::from_millis(step));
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
                    tracing::warn!(%e,"audio endpoint notification registration failed");
                    None
                }
            };
            let device_res = match source {
                CaptureSource::SystemLoopback => {
                    enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
                }
                CaptureSource::Microphone if id.is_some() => {
                    enumerator.GetDevice(&windows::core::HSTRING::from(id.unwrap_or_default()))
                }
                CaptureSource::Microphone => enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications)),
            };
            let device = match device_res {
                Ok(d) => d,
                Err(e) if id.is_some() || is_recoverable_wasapi_hresult(e.code()) => {
                    return SessionOutcome::Reinitialize {
                        reason: format!("GetDefaultAudioEndpoint: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                Err(e) => return SessionOutcome::Fatal(Box::new(e)),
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
                Err(msg) => return SessionOutcome::Fatal(msg.into()),
            };

            tracing::info!(
                "WASAPI Loopback: устройство аудио подключено ({} Гц, {} каналов, {} бит, align={}, {:?})",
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
                return SessionOutcome::Fatal("WASAPI capture buffer size overflow".into());
            };
            let mut scratch = Vec::new();
            if let Err(e) = scratch.try_reserve_exact(buffer_bytes) {
                return SessionOutcome::Fatal(Box::new(e));
            }
            scratch.resize(buffer_bytes, 0);

            if let Err(e) = start_capture_stream(ready, || audio_client.Start()) {
                if is_recoverable_wasapi_hresult(e.code()) {
                    return SessionOutcome::Reinitialize {
                        reason: format!("audio_client.Start: {:?}", e.code()),
                        had_audio: false,
                    };
                }
                return SessionOutcome::Fatal(Box::new(e));
            }

            tracing::info!(
                "WASAPI Loopback захват звука успешно запущен (event_driven={})!",
                event_enabled
            );

            let mut resampler = LinearStereoResampler::new(fmt.sample_rate);
            let mut had_audio = false;

            while is_running.load(Ordering::Relaxed) {
                if !is_active() {
                    let _ = audio_client.Stop();
                    return SessionOutcome::Paused;
                }
                if id.is_none() && changed.load(Ordering::Acquire) {
                    let _ = audio_client.Stop();
                    return SessionOutcome::Reinitialize {
                        reason: "default device changed".into(),
                        had_audio: true,
                    };
                }
                if event_enabled {
                    if let Some(ref ev) = event_guard {
                        // Ждём события готовности аудиобуфера WASAPI (таймаут 50 мс для проверки остановки).
                        let _ = WaitForSingleObject(ev.0, 50);
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }

                let mut packet_size = match capture_client.GetNextPacketSize() {
                    Ok(sz) => sz,
                    Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                        let _ = audio_client.Stop();
                        return SessionOutcome::Reinitialize {
                            reason: format!("GetNextPacketSize: {:?}", e.code()),
                            had_audio,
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
                        if is_recoverable_wasapi_hresult(e.code()) {
                            return SessionOutcome::Reinitialize {
                                reason: format!("GetBuffer: {:?}", e.code()),
                                had_audio,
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
                            if is_recoverable_wasapi_hresult(e.code()) {
                                return SessionOutcome::Reinitialize {
                                    reason: format!("ReleaseBuffer: {:?}", e.code()),
                                    had_audio,
                                };
                            }
                            return SessionOutcome::Fatal(Box::new(e));
                        }
                    };
                    had_audio = true;
                    if !packet.is_empty() && is_active() {
                        decode_capture_packet(packet, fmt, stereo_i16_buf);
                        if is_running.load(Ordering::Acquire) && is_active() {
                            let timestamp_us = start_instant.elapsed().as_micros() as u64;
                            if fmt.sample_rate == TARGET_SAMPLE_RATE {
                                emit_audio_chunks(stereo_i16_buf, timestamp_us, callback);
                            } else {
                                resampler.resample_into(stereo_i16_buf, resampled_i16_buf);
                                emit_audio_chunks(resampled_i16_buf, timestamp_us, callback);
                            }
                        }
                    }

                    packet_size = match capture_client.GetNextPacketSize() {
                        Ok(sz) => sz,
                        Err(e) if is_recoverable_wasapi_hresult(e.code()) => {
                            let _ = audio_client.Stop();
                            return SessionOutcome::Reinitialize {
                                reason: format!("GetNextPacketSize(loop): {:?}", e.code()),
                                had_audio,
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
        self.is_running.store(false, Ordering::Relaxed);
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
    fn output_listener_tracks_only_default_console_render_changes() {
        let changed = Arc::new(AtomicBool::new(false));
        let sink: IMMNotificationClient = DeviceChanged {
            source: CaptureSource::SystemLoopback,
            changed: changed.clone(),
        }
        .into();
        for (flow, role, expected) in [
            (eCapture, eConsole, false),
            (eRender, eCommunications, false),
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
        assert_eq!(chunk_sizes, vec![1360, 560]);
    }
}
