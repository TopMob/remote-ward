//! Виртуальный аудиовход (микрофон) хоста через WASAPI Render в виртуальный аудиокабель.
//!
//! Принимает поток 48 кГц стерео PCM16 от клиента (с микрофона ноутбука) и воспроизводит
//! его в виртуальный аудиокабель (например, VB-Audio Virtual Cable: `CABLE Input`),
//! благодаря чему приложения на хосте (Discord, игры, браузер) видят его как микрофон (`CABLE Output`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::core::GUID;
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows::Win32::Media::Audio::{
    eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};

const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// `PKEY_Device_FriendlyName` ({a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14)
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

const CANONICAL_SAMPLE_RATE: u32 = 48_000;
const CANONICAL_CHANNELS: usize = 2;
const CANONICAL_BLOCK_ALIGN: usize = 4;
const MAX_QUEUE_BYTES: usize = 48_000 * CANONICAL_BLOCK_ALIGN / 10; // ~100 мс

const VIRTUAL_CABLE_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio cable",
    "voicemeeter",
    "remoteward mic",
    "steam streaming microphone",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputSampleFormat {
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

impl OutputSampleFormat {
    #[inline]
    const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
            Self::Pcm32 | Self::Float32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioOutputFormat {
    sample_format: OutputSampleFormat,
    channels: usize,
    block_align: usize,
    sample_rate: u32,
}

impl AudioOutputFormat {
    const CANONICAL: Self = Self {
        sample_format: OutputSampleFormat::Pcm16,
        channels: CANONICAL_CHANNELS,
        block_align: CANONICAL_BLOCK_ALIGN,
        sample_rate: CANONICAL_SAMPLE_RATE,
    };
}

struct ComInitGuard(bool);

impl ComInitGuard {
    fn init_mta() -> Self {
        // SAFETY: Инициализируем MTA-апартамент в выделенном потоке WASAPI.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Парный CoUninitialize для успешного CoInitializeEx.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct CoTaskMemGuard(*mut std::ffi::c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Указатель выделен COM-аллокатором (GetMixFormat).
            unsafe {
                CoTaskMemFree(Some(self.0));
            }
        }
    }
}

pub fn is_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    VIRTUAL_CABLE_PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: OpenPropertyStore(STGM_READ) и чтение PKEY_Device_FriendlyName в MTA.
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
        let prop = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
        let s = prop.to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn find_virtual_cable_render_device(
    enumerator: &IMMDeviceEnumerator,
) -> Result<(IMMDevice, String), String> {
    // SAFETY: EnumAudioEndpoints возвращает коллекцию активных render-устройств.
    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?;

        let mut found_names = Vec::new();
        for idx in 0..count {
            let Ok(device) = collection.Item(idx) else {
                continue;
            };
            let Some(name) = read_device_friendly_name(&device) else {
                continue;
            };
            if is_virtual_cable_name(&name) {
                return Ok((device, name));
            }
            found_names.push(name);
        }

        tracing::debug!("Активные аудиовыходы на хосте: {:?}", found_names);
        Err(
            "На хосте не найден виртуальный аудиокабель (например, VB-Audio Virtual Cable: CABLE Input). \
             Установите его через scripts/setup_vbcable.ps1, чтобы микрофон клиента стал аудиовходом на ПК."
                .to_string(),
        )
    }
}

unsafe fn parse_wave_format(
    wfx_ptr: *const WAVEFORMATEX,
) -> Result<AudioOutputFormat, windows::core::Error> {
    if wfx_ptr.is_null() {
        return Err(windows::core::Error::from(E_POINTER));
    }
    let wfx = unsafe { std::ptr::read_unaligned(wfx_ptr) };
    let channels = wfx.nChannels as usize;
    let bits_per_sample = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign as usize;
    let sample_rate = wfx.nSamplesPerSec;
    let format_tag = wfx.wFormatTag;
    let cb_size = wfx.cbSize as usize;

    if channels == 0 || channels > 32 || sample_rate == 0 {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }

    let sample_format = match format_tag {
        WAVE_FORMAT_PCM_TAG => match bits_per_sample {
            16 => OutputSampleFormat::Pcm16,
            24 => OutputSampleFormat::Pcm24,
            32 => OutputSampleFormat::Pcm32,
            _ => return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT)),
        },
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits_per_sample == 32 => OutputSampleFormat::Float32,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            if cb_size < 22 {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            let ext = unsafe { std::ptr::read_unaligned(wfx_ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits_per_sample == 32 {
                OutputSampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                match bits_per_sample {
                    16 => OutputSampleFormat::Pcm16,
                    24 => OutputSampleFormat::Pcm24,
                    32 => OutputSampleFormat::Pcm32,
                    _ => return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT)),
                }
            } else {
                return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT));
            }
        }
        _ => return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT)),
    };

    if block_align != channels * sample_format.bytes_per_sample() {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }

    Ok(AudioOutputFormat {
        sample_format,
        channels,
        block_align,
        sample_rate,
    })
}

fn push_pcm_to_queue(queue: &mut VecDeque<u8>, pcm_bytes: &[u8]) {
    let aligned_len = pcm_bytes.len() & !(CANONICAL_BLOCK_ALIGN - 1);
    if aligned_len == 0 {
        return;
    }
    if queue.len() > MAX_QUEUE_BYTES {
        let drop_raw = queue.len() - (MAX_QUEUE_BYTES / 2);
        let drop_aligned = drop_raw & !(CANONICAL_BLOCK_ALIGN - 1);
        if drop_aligned > 0 {
            queue.drain(..drop_aligned.min(queue.len()));
        }
    }
    queue.extend(&pcm_bytes[..aligned_len]);
}

#[inline]
fn pop_canonical_stereo_frame(queue: &mut VecDeque<u8>) -> Option<[i16; 2]> {
    if queue.len() < CANONICAL_BLOCK_ALIGN {
        return None;
    }
    let l = i16::from_le_bytes([queue.pop_front()?, queue.pop_front()?]);
    let r = i16::from_le_bytes([queue.pop_front()?, queue.pop_front()?]);
    Some([l, r])
}

#[inline]
fn write_sample(dst: &mut [u8], format: OutputSampleFormat, sample_i16: i16) {
    match format {
        OutputSampleFormat::Pcm16 => dst[..2].copy_from_slice(&sample_i16.to_le_bytes()),
        OutputSampleFormat::Pcm24 => {
            let s24 = (sample_i16 as i32) << 8;
            let bytes = s24.to_le_bytes();
            dst[0] = bytes[0];
            dst[1] = bytes[1];
            dst[2] = bytes[2];
        }
        OutputSampleFormat::Pcm32 => {
            let s32 = (sample_i16 as i32) << 16;
            dst[..4].copy_from_slice(&s32.to_le_bytes());
        }
        OutputSampleFormat::Float32 => {
            let f = (sample_i16 as f32) / 32768.0;
            dst[..4].copy_from_slice(&f.to_le_bytes());
        }
    }
}

fn write_pcm_frames(queue: &mut VecDeque<u8>, dst: &mut [u8], format: AudioOutputFormat) {
    let bps = format.sample_format.bytes_per_sample();
    for frame in dst.chunks_exact_mut(format.block_align) {
        let Some([l, r]) = pop_canonical_stereo_frame(queue) else {
            frame.fill(0);
            continue;
        };
        if format.channels == 1 {
            let mono = (((l as i32) + (r as i32)) / 2) as i16;
            write_sample(&mut frame[..bps], format.sample_format, mono);
        } else {
            write_sample(&mut frame[..bps], format.sample_format, l);
            write_sample(&mut frame[bps..2 * bps], format.sample_format, r);
            if format.channels > 2 {
                frame[2 * bps..].fill(0);
            }
        }
    }
}

/// Поток воспроизведения микрофона клиента в виртуальный аудиокабель хоста.
pub struct VirtualMicPlayer {
    queue: Arc<Mutex<VecDeque<u8>>>,
    is_running: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    device_name: String,
}

fn supervise_output(
    running: &AtomicBool,
    ready: &AtomicBool,
    queue: &Mutex<VecDeque<u8>>,
    init_tx: std::sync::mpsc::Sender<Result<String, String>>,
    mut open: impl FnMut(&mut dyn FnMut(String)) -> Result<(), String>,
    mut wait: impl FnMut(Duration),
) {
    let mut init = Some(init_tx);
    let mut delay = Duration::from_millis(250);
    while running.load(Ordering::Acquire) {
        let result = open(&mut |name| {
            ready.store(true, Ordering::Release);
            if let Some(tx) = init.take() {
                let _ = tx.send(Ok(name));
            }
        });
        ready.store(false, Ordering::Release);
        queue.lock().clear();
        if !running.load(Ordering::Acquire) {
            break;
        }
        let error = result
            .err()
            .unwrap_or_else(|| "Вывод звука остановлен".into());
        if let Some(tx) = init.take() {
            let _ = tx.send(Err(error));
            break;
        }
        tracing::warn!(%error, ?delay, "Повторное открытие виртуального микрофона");
        wait(delay);
        delay = (delay * 2).min(Duration::from_secs(3));
    }
}

impl VirtualMicPlayer {
    pub fn start() -> Result<Self, String> {
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(32768)));
        let queue_clone = Arc::clone(&queue);
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_clone = Arc::clone(&is_running);

        let ready = Arc::new(AtomicBool::new(false));
        let worker_ready = ready.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<String, String>>();

        let thread_handle = std::thread::Builder::new()
            .name("virtual-mic-output".into())
            .spawn(move || {
                let _com = ComInitGuard::init_mta();
                supervise_output(
                    &is_running_clone,
                    &worker_ready,
                    &queue_clone,
                    init_tx,
                    |started| Self::run_loop(&is_running_clone, &queue_clone, started),
                    std::thread::park_timeout,
                );
            })
            .map_err(|e| format!("Не удалось запустить поток виртуального микрофона: {e}"))?;

        let device_name = init_rx.recv_timeout(Duration::from_secs(3)).map_err(|_| {
            is_running.store(false, Ordering::Release);
            thread_handle.thread().unpark();
            "Таймаут инициализации виртуального аудиокабеля".to_string()
        })??;

        Ok(Self {
            queue,
            is_running,
            ready,
            thread_handle: Some(thread_handle),
            device_name,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn queue_pcm(&self, pcm_bytes: &[u8]) {
        let mut q = self.queue.lock();
        if self.ready() {
            push_pcm_to_queue(&mut q, pcm_bytes);
        }
    }

    pub fn clear(&self) {
        self.queue.lock().clear();
    }

    fn run_loop(
        is_running: &AtomicBool,
        queue: &Mutex<VecDeque<u8>>,
        started: impl FnOnce(String),
    ) -> Result<(), String> {
        // SAFETY: COM инициализирован в MTA на этом потоке.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;

            let (device, dev_name) = find_virtual_cable_render_device(&enumerator)?;
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Не удалось открыть '{dev_name}': {e}"))?;
            let mix_ptr = audio_client
                .GetMixFormat()
                .map_err(|e| format!("GetMixFormat('{dev_name}'): {e}"))?;
            let _mix_guard = CoTaskMemGuard(mix_ptr as *mut std::ffi::c_void);
            let device_fmt =
                parse_wave_format(mix_ptr).map_err(|e| format!("parse_wave_format: {e}"))?;

            let canonical_wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM_TAG,
                nChannels: CANONICAL_CHANNELS as u16,
                nSamplesPerSec: CANONICAL_SAMPLE_RATE,
                nAvgBytesPerSec: CANONICAL_SAMPLE_RATE * CANONICAL_BLOCK_ALIGN as u32,
                nBlockAlign: CANONICAL_BLOCK_ALIGN as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };

            let buffer_duration = 250_000i64; // 25 мс
            let mut active_fmt = AudioOutputFormat::CANONICAL;
            let init_res = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                buffer_duration,
                0,
                &canonical_wfx,
                None,
            );
            if let Err(e) = init_res {
                tracing::debug!(
                    "Initialize canonical для '{dev_name}' отклонён ({:?}), пробуем mix format",
                    e
                );
                active_fmt = device_fmt;
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        buffer_duration,
                        0,
                        mix_ptr,
                        None,
                    )
                    .map_err(|e2| format!("IAudioClient::Initialize('{dev_name}'): {e2}"))?;
            }
            drop(_mix_guard);

            crate::audio::disable_session_ducking(&audio_client, "virtual-mic", false);
            let buffer_frames = audio_client
                .GetBufferSize()
                .map_err(|e| format!("GetBufferSize: {e}"))?;
            let render_client: IAudioRenderClient = audio_client
                .GetService()
                .map_err(|e| format!("GetService(IAudioRenderClient): {e}"))?;
            audio_client
                .Start()
                .map_err(|e| format!("IAudioClient::Start: {e}"))?;

            tracing::info!(
                "Виртуальный микрофон хоста запущен -> '{}' ({} Гц, {} кан.)",
                dev_name,
                active_fmt.sample_rate,
                active_fmt.channels
            );
            started(dev_name);
            let mut playback = crate::audio::Playback::default();
            while is_running.load(Ordering::Relaxed) {
                let padding = audio_client
                    .GetCurrentPadding()
                    .map_err(|e| format!("GetCurrentPadding: {e}"))?;
                let available = buffer_frames.saturating_sub(padding);
                if available > 0 {
                    let n = playback.render(
                        &mut queue.lock(),
                        available,
                        padding,
                        active_fmt.sample_rate,
                        Instant::now(),
                    );
                    if n > 0 {
                        let ptr = render_client
                            .GetBuffer(n)
                            .map_err(|e| format!("GetBuffer: {e}"))?;
                        if ptr.is_null() {
                            return Err("Пустой буфер WASAPI".into());
                        }
                        let dst = std::slice::from_raw_parts_mut(
                            ptr,
                            n as usize * active_fmt.block_align,
                        );
                        write_pcm_frames(&mut playback.samples, dst, active_fmt);
                        render_client
                            .ReleaseBuffer(n, 0)
                            .map_err(|e| format!("ReleaseBuffer: {e}"))?;
                    }
                }
                std::thread::sleep(Duration::from_millis(3));
            }

            let _ = audio_client.Stop();
            Ok(())
        }
    }
}

impl Drop for VirtualMicPlayer {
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
    fn cable_reopens_after_failure_without_playing_stale_audio() {
        let running = AtomicBool::new(true);
        let ready = AtomicBool::new(false);
        let queue = Mutex::new(VecDeque::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut attempts = 0;
        let mut waits = Vec::new();
        supervise_output(
            &running,
            &ready,
            &queue,
            tx,
            |started| {
                assert!(!ready.load(Ordering::Acquire));
                assert!(queue.lock().is_empty());
                attempts += 1;
                if attempts == 2 {
                    return Err("missing".into());
                }
                started("cable".into());
                assert!(ready.load(Ordering::Acquire));
                if attempts == 1 {
                    queue.lock().extend([1, 2, 3, 4]);
                    return Err("unplugged".into());
                }
                running.store(false, Ordering::Release);
                Ok(())
            },
            |delay| waits.push(delay.as_millis()),
        );
        assert_eq!(rx.into_iter().collect::<Vec<_>>(), [Ok("cable".into())]);
        assert_eq!(waits, [250, 500]);
        assert_eq!(attempts, 3);
        assert!(!ready.load(Ordering::Acquire));
    }

    #[test]
    fn detects_virtual_cable_names() {
        assert!(is_virtual_cable_name(
            "CABLE Input (VB-Audio Virtual Cable)"
        ));
        assert!(is_virtual_cable_name(
            "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"
        ));
        assert!(!is_virtual_cable_name("Speakers (Realtek(R) Audio)"));
    }
}
