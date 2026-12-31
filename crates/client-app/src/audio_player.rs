//! # Windows WASAPI Low-Latency Audio Player
//!
//! Воспроизводит аудиопоток с хоста через WASAPI Shared mode
//! напрямую в стандартные динамики/наушники клиента (буфер 60 мс и очередь до 100 мс)
//! с защитой от опустошения буфера (underflow concealment).

mod packets;
use packets::{AudioInbox, AudioSender};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use host_server::audio_capture::{device_id, watch_output, ComInitGuard};
use windows::core::GUID;
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_UNSUPPORTED_FORMAT,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

/// `KSDATAFORMAT_SUBTYPE_PCM` (`{00000001-0000-0010-8000-00aa00389b71}`)
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`{00000003-0000-0010-8000-00aa00389b71}`)
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

const CANONICAL_SAMPLE_RATE: u32 = 48_000;
const CANONICAL_CHANNELS: usize = 2;
const CANONICAL_BLOCK_ALIGN: usize = 4;
/// Максимум хранимого в очереди аудио (~100 мс @ 48 кГц стерео i16, кратно 4 байтам).
const MAX_QUEUE_BYTES: usize = 48_000 * CANONICAL_BLOCK_ALIGN / 10; // 19200 байт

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

/// Валидирует структуру `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` из WASAPI `GetMixFormat`.
///
/// # Safety
/// `wfx_ptr` должен быть либо null, либо указывать на валидный `WAVEFORMATEX`
/// (и при `wFormatTag == WAVE_FORMAT_EXTENSIBLE` и `cbSize >= 22` — на валидный `WAVEFORMATEXTENSIBLE`).
unsafe fn parse_wave_format(
    wfx_ptr: *const WAVEFORMATEX,
) -> Result<AudioOutputFormat, windows::core::Error> {
    if wfx_ptr.is_null() {
        return Err(windows::core::Error::from(E_POINTER));
    }

    // SAFETY: wfx_ptr проверен на не-null; read_unaligned безопасен для packed-структуры WAVEFORMATEX.
    let wfx = unsafe { std::ptr::read_unaligned(wfx_ptr) };
    let channels = wfx.nChannels as usize;
    let bits_per_sample = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign as usize;
    let sample_rate = wfx.nSamplesPerSec;
    let format_tag = wfx.wFormatTag;
    let cb_size = wfx.cbSize as usize;

    if channels == 0 || channels > 32 {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    if !(8_000..=384_000).contains(&sample_rate) {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    if bits_per_sample == 0 || (bits_per_sample & 7) != 0 {
        return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT));
    }

    let sample_format = match format_tag {
        WAVE_FORMAT_PCM_TAG => match bits_per_sample {
            16 => OutputSampleFormat::Pcm16,
            24 => OutputSampleFormat::Pcm24,
            32 => OutputSampleFormat::Pcm32,
            _ => return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT)),
        },
        WAVE_FORMAT_IEEE_FLOAT_TAG => match bits_per_sample {
            32 => OutputSampleFormat::Float32,
            _ => return Err(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT)),
        },
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            let min_ext_extra = std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                .saturating_sub(std::mem::size_of::<WAVEFORMATEX>());
            if cb_size < min_ext_extra {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            // SAFETY: format_tag == WAVE_FORMAT_EXTENSIBLE и cbSize >= 22 гарантируют наличие полей WAVEFORMATEXTENSIBLE.
            let ext = unsafe { std::ptr::read_unaligned(wfx_ptr as *const WAVEFORMATEXTENSIBLE) };
            let sub_format = ext.SubFormat;
            if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits_per_sample == 32 {
                OutputSampleFormat::Float32
            } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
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

    let expected_block_align = channels.checked_mul(sample_format.bytes_per_sample());
    if block_align == 0 || expected_block_align != Some(block_align) {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }

    Ok(AudioOutputFormat {
        sample_format,
        channels,
        block_align,
        sample_rate,
    })
}

#[inline]
fn write_sample(dst: &mut [u8], sample: i16, format: OutputSampleFormat) {
    match format {
        OutputSampleFormat::Pcm16 => {
            dst.copy_from_slice(&sample.to_le_bytes());
        }
        OutputSampleFormat::Pcm24 => {
            let [lo, hi] = sample.to_le_bytes();
            dst[0] = 0;
            dst[1] = lo;
            dst[2] = hi;
        }
        OutputSampleFormat::Pcm32 => {
            let s32 = (sample as i32) << 16;
            dst.copy_from_slice(&s32.to_le_bytes());
        }
        OutputSampleFormat::Float32 => {
            let sf32 = sample as f32 / 32768.0;
            dst.copy_from_slice(&sf32.to_le_bytes());
        }
    }
}

/// Добавляет 16-битные стерео PCM-байты в очередь с выравниванием по границе 4-байтового фрейма
/// и ограниченным сбросом переполнения без сдвига L/R каналов.
fn push_pcm_to_queue(queue: &mut VecDeque<u8>, pcm_bytes: &[u8]) {
    let usable_len = pcm_bytes.len() & !3;
    if usable_len == 0 {
        return;
    }
    let slice = if usable_len > MAX_QUEUE_BYTES {
        let start = usable_len - MAX_QUEUE_BYTES;
        &pcm_bytes[start..usable_len]
    } else {
        &pcm_bytes[..usable_len]
    };
    if queue.len().saturating_add(slice.len()) > MAX_QUEUE_BYTES {
        let target = if slice.len() > MAX_QUEUE_BYTES / 2 {
            MAX_QUEUE_BYTES.saturating_sub(slice.len()) & !3
        } else {
            MAX_QUEUE_BYTES / 2
        };
        let to_drain = queue.len().saturating_sub(target).saturating_add(3) & !3;
        let to_drain = to_drain.min(queue.len() & !3);
        queue.drain(..to_drain);
    }
    queue.extend(slice);
}

/// Копирует до `max_bytes` (выровненных по 4 байтам) из `queue` в переиспользуемый `scratch` без аллокаций.
#[cfg(test)]
fn drain_queue_into_scratch(queue: &mut VecDeque<u8>, scratch: &mut Vec<u8>, max_bytes: usize) {
    scratch.clear();
    let aligned_max = max_bytes & !3;
    let to_take = queue.len().min(aligned_max) & !3;
    if to_take == 0 {
        return;
    }
    let (first, second) = queue.as_slices();
    let first_copy = first.len().min(to_take);
    scratch.extend_from_slice(&first[..first_copy]);
    let rem = to_take - first_copy;
    if rem > 0 {
        scratch.extend_from_slice(&second[..rem]);
    }
    queue.drain(..to_take);
}

/// Безопасно записывает входной 16-битный стерео PCM из `src_bytes` в WASAPI-буфер `dst_bytes`
/// строго в пределах `frames * format.block_align`, с конвертацией разрядности и каналов (Zero-Allocation).
fn write_pcm_frames_from_slice(src_bytes: &[u8], dst_bytes: &mut [u8], format: AudioOutputFormat) {
    if dst_bytes.is_empty() || format.block_align == 0 {
        return;
    }

    // Быстрый путь: нативный 16-bit Stereo PCM (nBlockAlign == 4)
    if format.sample_format == OutputSampleFormat::Pcm16
        && format.channels == CANONICAL_CHANNELS
        && format.block_align == CANONICAL_BLOCK_ALIGN
    {
        let usable_dst = dst_bytes.len() & !3;
        let available = src_bytes.len().min(usable_dst) & !3;
        if available > 0 {
            dst_bytes[..available].copy_from_slice(&src_bytes[..available]);
        }
        if available < dst_bytes.len() {
            dst_bytes[available..].fill(0);
        }
        return;
    }

    let bps = format.sample_format.bytes_per_sample();
    let mut src_chunks = src_bytes.chunks_exact(CANONICAL_BLOCK_ALIGN);
    let mut chunks = dst_bytes.chunks_exact_mut(format.block_align);
    for frame_out in &mut chunks {
        let Some(frame_in) = src_chunks.next() else {
            frame_out.fill(0);
            continue;
        };

        let l = i16::from_le_bytes([frame_in[0], frame_in[1]]);
        let r = i16::from_le_bytes([frame_in[2], frame_in[3]]);

        if format.channels == 1 {
            let mono = ((l as i32 + r as i32) / 2) as i16;
            write_sample(&mut frame_out[..bps], mono, format.sample_format);
        } else {
            write_sample(&mut frame_out[..bps], l, format.sample_format);
            write_sample(&mut frame_out[bps..2 * bps], r, format.sample_format);
            if format.channels > 2 {
                frame_out[2 * bps..].fill(0);
            }
        }
    }
    let remainder = chunks.into_remainder();
    if !remainder.is_empty() {
        remainder.fill(0);
    }
}

/// Безопасно записывает входной 16-битный стерео PCM из `queue` в WASAPI-буфер `dst_bytes`
/// строго в пределах `frames * format.block_align`, с конвертацией разрядности и каналов (Zero-Allocation).
#[cfg(test)]
fn write_pcm_frames(queue: &mut VecDeque<u8>, dst_bytes: &mut [u8], format: AudioOutputFormat) {
    if dst_bytes.is_empty() || format.block_align == 0 {
        return;
    }
    let frames = dst_bytes.len() / format.block_align;
    let needed = frames.saturating_mul(CANONICAL_BLOCK_ALIGN);
    let to_take = queue.len().min(needed) & !3;
    if to_take > 0 {
        let slice = queue.make_contiguous();
        write_pcm_frames_from_slice(&slice[..to_take], dst_bytes, format);
        queue.drain(..to_take);
    } else {
        dst_bytes.fill(0);
    }
}

struct DefaultOutputCheck {
    changed: Option<Arc<AtomicBool>>,
    retry_at: Option<Instant>,
}

impl DefaultOutputCheck {
    const POLL_DELAY: Duration = Duration::from_millis(400);

    fn new(changed: Option<Arc<AtomicBool>>, now: Instant) -> Self {
        Self {
            retry_at: changed.is_none().then(|| now + Self::POLL_DELAY),
            changed,
        }
    }

    fn needs_reopen(
        &mut self,
        now: Instant,
        active_id: &str,
        current_id: impl FnOnce() -> windows::core::Result<String>,
    ) -> bool {
        let notified = self
            .changed
            .as_ref()
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel));
        if !notified && self.retry_at.is_none_or(|due| now < due) {
            return false;
        }
        let id = current_id();
        self.retry_at = (self.changed.is_none() || id.is_err()).then(|| now + Self::POLL_DELAY);
        id.is_ok_and(|id| id != active_id)
    }
}

struct ActiveAudioEndpoint {
    stream: host_server::audio_capture::RenderStream,
    buffer_frame_count: u32,
    device_id: String,
    format: AudioOutputFormat,
}

unsafe fn init_endpoint(
    enumerator: &IMMDeviceEnumerator,
    selected: Option<&str>,
) -> Result<ActiveAudioEndpoint, windows::core::Error> {
    let device = match selected {
        Some(id) => enumerator.GetDevice(&windows::core::HSTRING::from(id))?,
        None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
    };
    let device_id = device_id(&device)?;

    let (stream, format) = host_server::audio_capture::RenderStream::open(
        &device,
        600_000,
        AudioOutputFormat::CANONICAL,
        |ptr| parse_wave_format(ptr),
    )?;
    let buffer_frame_count = stream.start("audio-player", true)?;

    Ok(ActiveAudioEndpoint {
        stream,
        buffer_frame_count,
        device_id,
        format,
    })
}

#[derive(Default)]
pub(crate) struct PlaybackWindow {
    pub min_ms: Option<u32>,
    pub max_ms: Option<u32>,
    pub gap_us: Option<u64>,
}

impl PlaybackWindow {
    fn record(&mut self, queue_ms: u32, gap: Option<Duration>) {
        self.min_ms = Some(self.min_ms.unwrap_or(queue_ms).min(queue_ms));
        self.max_ms = self.max_ms.max(Some(queue_ms));
        self.gap_us = self.gap_us.max(gap.map(|d| d.as_micros() as u64));
    }
}

#[derive(Default)]
pub struct Sound {
    pub output: Mutex<Option<String>>,
    pub input: Mutex<Option<String>>,
    pub devices: Mutex<host_server::audio_capture::Devices>,
    pub refreshing: AtomicBool,
    pub meter: AtomicBool,
    pub peak: std::sync::atomic::AtomicU32,
    pub underruns: std::sync::atomic::AtomicU32,
    pub enabled: AtomicBool,
    pub confirmed: AtomicBool,
    pub volume: std::sync::atomic::AtomicU32,
    pub queue_ms: std::sync::atomic::AtomicU32,
    pub concealed: std::sync::atomic::AtomicU32,
    pub dropped: AtomicU32,
    pub decode_errors: AtomicU32,
    pub discontinuities: AtomicU32,
    generation: AtomicU32,
    pub ready: AtomicBool,
    pub(crate) playback_window: Option<Mutex<PlaybackWindow>>,
    pub(crate) output_restarts: AtomicU32,
    pub(crate) output_errors: AtomicU32,
    player_thread: Mutex<Option<std::thread::Thread>>,
}

impl Sound {
    pub(crate) fn toggle(&self) -> bool {
        let enabled = !self.enabled.fetch_xor(true, Ordering::AcqRel);
        if !enabled {
            self.generation.fetch_add(1, Ordering::Release);
        }
        if let Some(thread) = self.player_thread.lock().as_ref() {
            thread.unpark();
        }
        enabled
    }
}

pub struct WasapiAudioPlayer {
    pub(crate) packets: AudioSender,
    is_running: Arc<AtomicBool>,
    sound: Arc<Sound>,
    audio_queue: Arc<Mutex<VecDeque<u8>>>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiAudioPlayer {
    /// Инициализация и запуск фонового плеера WASAPI
    pub fn new(sound: Arc<Sound>) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_clone = Arc::clone(&is_running);
        let audio_queue = Arc::new(Mutex::new(VecDeque::with_capacity(32768)));
        let audio_queue_clone = Arc::clone(&audio_queue);
        let sound_clone = Arc::clone(&sound);
        let (packets, inbox) = packets::channel(sound.clone());

        let thread_handle = std::thread::Builder::new()
            .name("audio-player".into())
            .spawn(move || {
                let _com = match ComInitGuard::init_mta() {
                    Ok(guard) => guard,
                    Err(e) => {
                        tracing::warn!(%e, "WASAPI player COM initialization failed");
                        return;
                    }
                };
                let mut retry_delay = Duration::from_millis(250);
                let mut last_selected = sound_clone.output.lock().clone();

                while is_running_clone.load(Ordering::Acquire) {
                    if !sound_clone.enabled.load(Ordering::Acquire) {
                        sound_clone.ready.store(false, Ordering::Release);
                        sound_clone.queue_ms.store(0, Ordering::Relaxed);
                        audio_queue_clone.lock().clear();
                        std::thread::park_timeout(Duration::from_millis(50));
                        continue;
                    }
                    let current_selected = sound_clone.output.lock().clone();
                    if current_selected != last_selected {
                        last_selected = current_selected;
                        retry_delay = Duration::from_millis(250);
                    }
                    let started = Instant::now();
                    let result = Self::run_playback_loop(
                        &is_running_clone,
                        &audio_queue_clone,
                        &sound_clone,
                        &inbox,
                    );
                    sound_clone.ready.store(false, Ordering::Release);
                    sound_clone.queue_ms.store(0, Ordering::Relaxed);
                    audio_queue_clone.lock().clear();
                    match result {
                        Ok(()) => retry_delay = Duration::from_millis(250),
                        Err(e) => {
                            sound_clone.output_errors.fetch_add(1, Ordering::Relaxed);
                            if started.elapsed() >= Duration::from_secs(2) {
                                retry_delay = Duration::from_millis(250);
                            }
                            tracing::warn!(%e, retry_ms = retry_delay.as_millis(), "Retrying WASAPI playback");
                            std::thread::park_timeout(retry_delay);
                            retry_delay = (retry_delay * 2).min(Duration::from_secs(4));
                        }
                    }
                }
            })?;
        *sound.player_thread.lock() = Some(thread_handle.thread().clone());

        Ok(Self {
            packets,
            is_running,
            sound,
            audio_queue,
            thread_handle: Some(thread_handle),
        })
    }

    /// Добавить полученные от хоста PCM семплы (16 бит, 48 кГц, стерео) в очередь воспроизведения
    pub fn queue_pcm(&self, pcm_bytes: &[u8]) {
        if (pcm_bytes.len() & !3) == 0 {
            return;
        }
        let mut queue = self.audio_queue.lock();
        push_pcm_to_queue(&mut queue, pcm_bytes);
    }

    fn run_playback_loop(
        is_running: &AtomicBool,
        audio_queue: &Mutex<VecDeque<u8>>,
        sound: &Sound,
        inbox: &AudioInbox,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            let (_registration, changed) = match watch_output(&enumerator) {
                Ok((registration, flag)) => (Some(registration), Some(flag)),
                Err(e) => {
                    tracing::warn!(%e, "WASAPI output notifications unavailable, using polling");
                    (None, None)
                }
            };
            let mut output_check = DefaultOutputCheck::new(changed, Instant::now());
            let mut selected = sound.output.lock().clone();
            let mut active = init_endpoint(&enumerator, selected.as_deref())?;
            tracing::info!(
                "WASAPI Audio Player успешно запущен (буфер {} фреймов)",
                active.buffer_frame_count
            );

            let mut playback = host_server::audio::Playback::default();
            let mut decoder = host_server::audio::AudioRx::default();
            let generation = sound.generation.load(Ordering::Acquire);
            let mut previous_render = None;
            sound.ready.store(true, Ordering::Release);
            while is_running.load(Ordering::Relaxed) && sound.enabled.load(Ordering::Acquire) {
                active.stream.wait();
                if !is_running.load(Ordering::Acquire)
                    || !sound.enabled.load(Ordering::Acquire)
                    || generation != sound.generation.load(Ordering::Acquire)
                {
                    break;
                }

                let mut need_reinit = selected != *sound.output.lock();
                if !need_reinit && selected.is_none() {
                    need_reinit =
                        output_check.needs_reopen(Instant::now(), &active.device_id, || {
                            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                            device_id(&device)
                        });
                }

                if !need_reinit {
                    inbox.drain(&mut decoder, generation, sound, |pcm| {
                        push_pcm_to_queue(&mut audio_queue.lock(), pcm);
                    });
                    let pad_res = active.stream.padding();
                    match pad_res {
                        Ok(padding) => {
                            let mut queue = audio_queue.lock();
                            let queue_ms = (queue.len() / 192) as u32
                                + padding.saturating_mul(1000) / active.format.sample_rate;
                            sound.queue_ms.store(queue_ms, Ordering::Relaxed);
                            if let Some(window) = &sound.playback_window {
                                let now = Instant::now();
                                let gap =
                                    previous_render.replace(now).map(|t| now.duration_since(t));
                                window.lock().record(queue_ms, gap);
                            }
                            let before = playback.underruns;
                            let n = playback.render(
                                &mut queue,
                                active.buffer_frame_count.saturating_sub(padding),
                                padding,
                                active.format.sample_rate,
                                Instant::now(),
                            );
                            if playback.underruns != before {
                                sound.underruns.fetch_add(1, Ordering::Relaxed);
                            }
                            drop(queue);
                            if n > 0 {
                                let volume = sound.volume.load(Ordering::Relaxed).min(100) as i32;
                                need_reinit = if volume == 0 {
                                    active.stream.write(n, |dst| dst.fill(0)).is_err()
                                } else {
                                    if volume != 100 {
                                        for sample in
                                            playback.samples.make_contiguous().chunks_exact_mut(2)
                                        {
                                            let value =
                                                i16::from_le_bytes([sample[0], sample[1]]) as i32;
                                            sample.copy_from_slice(
                                                &((value * volume / 100) as i16).to_le_bytes(),
                                            );
                                        }
                                    }
                                    active
                                        .stream
                                        .write(n, |dst| {
                                            write_pcm_frames_from_slice(
                                                playback.samples.make_contiguous(),
                                                dst,
                                                active.format,
                                            );
                                        })
                                        .is_err()
                                };
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                "[WASAPI] Устройство вывода сброшено ОС ({:?}), переподключение...",
                                e
                            );
                            need_reinit = true;
                        }
                    }
                }

                if need_reinit {
                    sound.output_restarts.fetch_add(1, Ordering::Relaxed);
                    let _ = active.stream.stop();
                    audio_queue.lock().clear();
                    decoder = Default::default();
                    selected = sound.output.lock().clone();
                    active = init_endpoint(&enumerator, selected.as_deref())?;
                    tracing::info!("[WASAPI] Звук переключен на актуальное устройство");
                    playback = Default::default();
                }
            }

            let _ = active.stream.stop();
        }

        Ok(())
    }
}

impl Drop for WasapiAudioPlayer {
    fn drop(&mut self) {
        self.is_running.store(false, Ordering::Relaxed);
        self.sound.player_thread.lock().take();
        if let Some(handle) = self.thread_handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0;

    #[test]
    fn playback_window_retains_short_dips_and_resets() {
        let mut window = PlaybackWindow::default();
        window.record(44, None);
        window.record(0, Some(Duration::from_millis(32)));
        window.record(27, Some(Duration::from_millis(10)));
        let sample = std::mem::take(&mut window);
        assert_eq!(
            (sample.min_ms, sample.max_ms, sample.gap_us),
            (Some(0), Some(44), Some(32000))
        );
        assert!(window.min_ms.is_none());
    }

    #[test]
    fn output_notifications_avoid_polling_and_keep_changes_during_lookup() {
        let now = Instant::now();
        let changed = Arc::new(AtomicBool::new(false));
        let mut check = DefaultOutputCheck::new(Some(changed.clone()), now);
        let later = now + Duration::from_secs(60);
        assert!(!check.needs_reopen(later, "a", || unreachable!()));
        changed.store(true, Ordering::Release);
        assert!(!check.needs_reopen(later, "a", || {
            changed.store(true, Ordering::Release);
            Ok("a".into())
        }));
        assert!(check.needs_reopen(later, "a", || Ok("b".into())));
        assert!(!check.needs_reopen(later + Duration::from_secs(60), "b", || unreachable!()));
    }

    #[test]
    fn output_lookup_retries_only_until_success_unless_registration_failed() {
        let now = Instant::now();
        let later = now + DefaultOutputCheck::POLL_DELAY;
        let mut check = DefaultOutputCheck::new(Some(Arc::new(AtomicBool::new(true))), now);
        assert!(!check.needs_reopen(now, "a", || Err(E_POINTER.into())));
        assert!(!check.needs_reopen(now, "a", || unreachable!()));
        assert!(check.needs_reopen(later, "a", || Ok("b".into())));
        assert!(!check.needs_reopen(
            later + DefaultOutputCheck::POLL_DELAY,
            "b",
            || unreachable!()
        ));

        let mut fallback = DefaultOutputCheck::new(None, now);
        assert!(!fallback.needs_reopen(now, "a", || unreachable!()));
        assert!(!fallback.needs_reopen(later, "a", || Ok("a".into())));
        assert!(!fallback.needs_reopen(later, "a", || unreachable!()));
        assert!(
            fallback.needs_reopen(later + DefaultOutputCheck::POLL_DELAY, "a", || Ok(
                "b".into()
            ))
        );
    }

    fn make_extensible(
        channels: u16,
        sample_rate: u32,
        bits: u16,
        block_align: u16,
        sub_format: GUID,
    ) -> WAVEFORMATEXTENSIBLE {
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
                nChannels: channels,
                nSamplesPerSec: sample_rate,
                nAvgBytesPerSec: sample_rate * block_align as u32,
                nBlockAlign: block_align,
                wBitsPerSample: bits,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: bits,
            },
            dwChannelMask: 0,
            SubFormat: sub_format,
        }
    }

    #[test]
    fn parse_extensible_pcm32_is_not_float() {
        let ext = make_extensible(2, 48_000, 32, 8, KSDATAFORMAT_SUBTYPE_PCM);
        let fmt = unsafe { parse_wave_format(&ext.Format as *const WAVEFORMATEX) }
            .expect("valid 32-bit PCM extensible");
        assert_eq!(fmt.sample_format, OutputSampleFormat::Pcm32);
        assert_eq!(fmt.channels, 2);
        assert_eq!(fmt.block_align, 8);
    }

    #[test]
    fn parse_extensible_float32_surround() {
        let ext = make_extensible(6, 48_000, 32, 24, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        let fmt = unsafe { parse_wave_format(&ext.Format as *const WAVEFORMATEX) }
            .expect("valid 5.1 float32 extensible");
        assert_eq!(fmt.sample_format, OutputSampleFormat::Float32);
        assert_eq!(fmt.channels, 6);
        assert_eq!(fmt.block_align, 24);
    }

    #[test]
    fn parse_rejects_mismatched_block_align_and_truncated_extensible() {
        let bad_align = make_extensible(2, 48_000, 32, 4, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        assert!(unsafe { parse_wave_format(&bad_align.Format as *const WAVEFORMATEX) }.is_err());

        let mut truncated = make_extensible(2, 48_000, 32, 8, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        truncated.Format.cbSize = 8;
        assert!(unsafe { parse_wave_format(&truncated.Format as *const WAVEFORMATEX) }.is_err());
    }

    #[test]
    fn write_pcm32_writes_exact_int32_not_float() {
        let mut queue = VecDeque::new();
        queue.extend(16384i16.to_le_bytes());
        queue.extend((-16384i16).to_le_bytes());

        let fmt = AudioOutputFormat {
            sample_format: OutputSampleFormat::Pcm32,
            channels: 2,
            block_align: 8,
            sample_rate: 48_000,
        };
        let mut dst = [0xAAu8; 16]; // 2 frames (second frame should be zeroed on underflow)
        write_pcm_frames(&mut queue, &mut dst, fmt);

        let l = i32::from_le_bytes(dst[0..4].try_into().unwrap());
        let r = i32::from_le_bytes(dst[4..8].try_into().unwrap());
        assert_eq!(l, 16384i32 << 16);
        assert_eq!(r, (-16384i32) << 16);
        assert_eq!(&dst[8..16], &[0u8; 8]);
    }

    #[test]
    fn write_mono_downmix_and_surround_upmix_stay_in_bounds() {
        let mut queue = VecDeque::new();
        queue.extend(1000i16.to_le_bytes());
        queue.extend(3000i16.to_le_bytes());

        let mono_fmt = AudioOutputFormat {
            sample_format: OutputSampleFormat::Pcm16,
            channels: 1,
            block_align: 2,
            sample_rate: 48_000,
        };
        let mut mono_dst = [0xFFu8; 2];
        write_pcm_frames(&mut queue, &mut mono_dst, mono_fmt);
        assert_eq!(i16::from_le_bytes(mono_dst), 2000);

        let mut q2 = VecDeque::new();
        q2.extend(16384i16.to_le_bytes());
        q2.extend((-16384i16).to_le_bytes());
        let surround_fmt = AudioOutputFormat {
            sample_format: OutputSampleFormat::Float32,
            channels: 6,
            block_align: 24,
            sample_rate: 48_000,
        };
        let mut sur_dst = [0xFFu8; 24];
        write_pcm_frames(&mut q2, &mut sur_dst, surround_fmt);
        let fl = f32::from_le_bytes(sur_dst[0..4].try_into().unwrap());
        let fr = f32::from_le_bytes(sur_dst[4..8].try_into().unwrap());
        assert!((fl - 0.5).abs() < 1e-6);
        assert!((fr + 0.5).abs() < 1e-6);
        assert_eq!(&sur_dst[8..24], &[0u8; 16]);
    }

    #[test]
    fn queue_pcm_preserves_4byte_frame_alignment_on_unaligned_and_overflow() {
        let mut queue = VecDeque::with_capacity(32768);

        // Вход длиной 3 байта должен полностью игнорироваться, а 7 байт -> только 4.
        push_pcm_to_queue(&mut queue, &[0x11, 0x22, 0x33]);
        assert_eq!(queue.len(), 0);

        let mut unaligned_chunk = Vec::new();
        unaligned_chunk.extend_from_slice(&100i16.to_le_bytes());
        unaligned_chunk.extend_from_slice(&(-100i16).to_le_bytes());
        unaligned_chunk.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // 3 лишних неполных байта
        push_pcm_to_queue(&mut queue, &unaligned_chunk);
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.len() % CANONICAL_BLOCK_ALIGN, 0);

        // Заполняем выше MAX_QUEUE_BYTES, чтобы вызвать drain переполнения
        let mut frame_id = 1i16;
        for _ in 0..20 {
            let mut pkt = Vec::with_capacity(1203);
            for _ in 0..300 {
                pkt.extend_from_slice(&frame_id.to_le_bytes());
                pkt.extend_from_slice(&(-frame_id).to_le_bytes());
                frame_id = frame_id.wrapping_add(1);
            }
            // Добавляем 3 лишних невыровненных байта в каждый пакет
            pkt.extend_from_slice(&[0xDE, 0xAD, 0xBE]);
            push_pcm_to_queue(&mut queue, &pkt);
            assert_eq!(queue.len() % CANONICAL_BLOCK_ALIGN, 0);
            assert!(queue.len() <= MAX_QUEUE_BYTES);
        }

        let mut last_pkt = Vec::new();
        last_pkt.extend_from_slice(&frame_id.to_le_bytes());
        last_pkt.extend_from_slice(&(-frame_id).to_le_bytes());
        last_pkt.push(0x99); // невыровненный хвост
        push_pcm_to_queue(&mut queue, &last_pkt);

        assert_eq!(queue.len() % CANONICAL_BLOCK_ALIGN, 0);
        assert!(queue.len() <= MAX_QUEUE_BYTES);

        // Проверяем, что все L/R сэмплы в очереди остались выровнены и инвариант l == -r сохранен
        let mut scratch = Vec::with_capacity(queue.len());
        let len = queue.len();
        drain_queue_into_scratch(&mut queue, &mut scratch, len);
        assert!(queue.is_empty());
        assert_eq!(scratch.len() % CANONICAL_BLOCK_ALIGN, 0);
        for frame in scratch.chunks_exact(4) {
            let l = i16::from_le_bytes([frame[0], frame[1]]);
            let r = i16::from_le_bytes([frame[2], frame[3]]);
            assert_eq!(l, -r);
        }

        let oversized = vec![0x5Au8; MAX_QUEUE_BYTES + 1024];
        push_pcm_to_queue(&mut queue, &oversized);
        assert_eq!(queue.len(), MAX_QUEUE_BYTES);
    }
}
