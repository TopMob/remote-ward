//! Виртуальный аудиовход (микрофон) хоста через WASAPI Render в виртуальный аудиокабель.
//!
//! Принимает поток 48 кГц стерео PCM16 от клиента (с микрофона ноутбука) и воспроизводит
//! его в виртуальный аудиокабель (например, VB-Audio Virtual Cable: `CABLE Input`),
//! благодаря чему приложения на хосте (Discord, игры, браузер) видят его как микрофон (`CABLE Output`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio_capture::{
    device_id, read_default_output_id, ComInitGuard, EventHandleGuard, MmcssGuard, WaitOutcome,
};
use parking_lot::{Condvar, Mutex};
use windows::core::GUID;
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows::Win32::Media::Audio::{
    eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_UNSUPPORTED_FORMAT,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, STGM_READ};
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
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(3);
const STABLE_SESSION_DURATION: Duration = Duration::from_secs(5);
const PREVIOUS_WORKER_WAIT: Duration = Duration::from_secs(2);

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

pub fn is_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    VIRTUAL_CABLE_PATTERNS.iter().any(|pat| lower.contains(pat))
}

pub(crate) fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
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
) -> Result<(IMMDevice, String, String), String> {
    // SAFETY: EnumAudioEndpoints возвращает коллекцию активных render-устройств.
    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?;

        let output = read_default_output_id(enumerator).map_err(|e| e.to_string())?;
        let preferred = std::env::var("REMOTE_WARD_MIC_CABLE").ok();
        let mut conflict = false;
        for idx in 0..count {
            let Ok(device) = collection.Item(idx) else {
                continue;
            };
            let Some(name) = read_device_friendly_name(&device) else {
                continue;
            };
            if is_virtual_cable_name(&name)
                && preferred
                    .as_ref()
                    .is_none_or(|value| name.eq_ignore_ascii_case(value))
            {
                let id = device_id(&device).map_err(|e| e.to_string())?;
                if output.as_deref() == Some(id.as_str()) {
                    conflict = true;
                    continue;
                }
                return Ok((device, name, id));
            }
        }
        if conflict {
            return Err("Виртуальный кабель занят системным звуком. Выберите другой выход Windows на хосте.".into());
        }
        Err(
            "На хосте не найден виртуальный аудиокабель (например, VB-Audio Virtual Cable: CABLE Input). \
             Установите его через scripts/setup_vbcable.ps1, чтобы микрофон клиента стал аудиовходом на ПК."
                .to_string(),
        )
    }
}

fn default_output_conflicts<E>(cable_id: &str, default_output: &Result<Option<String>, E>) -> bool {
    match default_output {
        Ok(Some(id)) => id == cable_id,
        Ok(None) => false,
        Err(_) => true,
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
    let incoming = if aligned_len > MAX_QUEUE_BYTES {
        &pcm_bytes[aligned_len - MAX_QUEUE_BYTES..aligned_len]
    } else {
        &pcm_bytes[..aligned_len]
    };
    let total = queue.len().saturating_add(incoming.len());
    if total > MAX_QUEUE_BYTES {
        let excess = total - MAX_QUEUE_BYTES;
        let drop_aligned = excess
            .div_ceil(CANONICAL_BLOCK_ALIGN)
            .saturating_mul(CANONICAL_BLOCK_ALIGN)
            .min(queue.len());
        if drop_aligned > 0 {
            queue.drain(..drop_aligned);
        }
    }
    queue.extend(incoming);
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

struct MicShared {
    queue: Mutex<VecDeque<u8>>,
    is_running: AtomicBool,
    ready: AtomicBool,
    clear_epoch: AtomicU64,
    stop: Option<EventHandleGuard>,
    done: Mutex<bool>,
    done_cvar: Condvar,
}

fn clear_shared_queue(queue: &Mutex<VecDeque<u8>>, clear_epoch: &AtomicU64) {
    let mut q = queue.lock();
    clear_epoch.fetch_add(1, Ordering::Release);
    q.clear();
}

impl MicShared {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(32768)),
            is_running: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            clear_epoch: AtomicU64::new(0),
            stop: EventHandleGuard::create_manual_reset(),
            done: Mutex::new(false),
            done_cvar: Condvar::new(),
        }
    }

    fn request_stop(&self) {
        self.is_running.store(false, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        if let Some(stop) = &self.stop {
            stop.signal();
        }
    }

    fn clear(&self) {
        clear_shared_queue(&self.queue, &self.clear_epoch);
    }

    fn wait_done(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut done = self.done.lock();
        while !*done {
            if self.done_cvar.wait_until(&mut done, deadline).timed_out() {
                break;
            }
        }
        *done
    }

    fn mark_done(&self) {
        *self.done.lock() = true;
        self.done_cvar.notify_all();
    }

    fn wait_retry(&self, delay: Duration) {
        if let Some(stop) = &self.stop {
            let _ = stop.wait_timeout(delay);
        } else {
            std::thread::park_timeout(delay);
        }
    }
}

struct DoneGuard(Arc<MicShared>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.mark_done();
    }
}

#[derive(Clone)]
pub struct VirtualMicWriter {
    shared: Arc<MicShared>,
}

impl VirtualMicWriter {
    pub fn ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    pub fn queue_pcm(&self, pcm_bytes: &[u8]) {
        if !self.ready() {
            return;
        }
        let mut q = self.shared.queue.lock();
        if self.ready() {
            push_pcm_to_queue(&mut q, pcm_bytes);
        }
    }

    pub fn clear(&self) {
        self.shared.clear();
    }
}

fn drain_shared_queue(
    shared_queue: &Mutex<VecDeque<u8>>,
    clear_epoch: &AtomicU64,
    seen_epoch: &mut u64,
    local: &mut VecDeque<u8>,
) {
    let mut incoming = shared_queue.lock();
    let epoch = clear_epoch.load(Ordering::Acquire);
    if epoch != *seen_epoch {
        *seen_epoch = epoch;
        local.clear();
    }
    if incoming.is_empty() {
        return;
    }
    let bytes = incoming.make_contiguous();
    push_pcm_to_queue(local, bytes);
    incoming.clear();
}

static ACTIVE_MIC_SLOT: Mutex<Option<Arc<MicShared>>> = Mutex::new(None);

/// Поток воспроизведения микрофона клиента в виртуальный аудиокабель хоста.
pub struct VirtualMicPlayer {
    shared: Arc<MicShared>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    device_name: String,
}

struct OutputState<'a> {
    running: &'a AtomicBool,
    ready: &'a AtomicBool,
    queue: &'a Mutex<VecDeque<u8>>,
    clear_epoch: &'a AtomicU64,
}

fn supervise_output(
    state: OutputState<'_>,
    init_tx: std::sync::mpsc::Sender<Result<String, String>>,
    mut open: impl FnMut(&mut dyn FnMut(String)) -> Result<(), String>,
    mut wait: impl FnMut(Duration),
    mut now: impl FnMut() -> Instant,
) {
    let mut init = Some(init_tx);
    let mut delay = INITIAL_RETRY_DELAY;
    while state.running.load(Ordering::Acquire) {
        let mut started_at = None;
        let result = open(&mut |name| {
            started_at = Some(now());
            state.ready.store(true, Ordering::Release);
            if let Some(tx) = init.take() {
                let _ = tx.send(Ok(name));
            }
        });
        state.ready.store(false, Ordering::Release);
        clear_shared_queue(state.queue, state.clear_epoch);
        if !state.running.load(Ordering::Acquire) {
            break;
        }
        let error = result
            .err()
            .unwrap_or_else(|| "Вывод звука остановлен".into());
        if let Some(tx) = init.take() {
            let _ = tx.send(Err(error));
            break;
        }
        if started_at
            .is_some_and(|at| now().saturating_duration_since(at) >= STABLE_SESSION_DURATION)
        {
            delay = INITIAL_RETRY_DELAY;
        }
        tracing::warn!(%error, ?delay, "Повторное открытие виртуального микрофона");
        wait(delay);
        delay = (delay * 2).min(MAX_RETRY_DELAY);
    }
}

impl VirtualMicPlayer {
    pub fn start() -> Result<Self, String> {
        let mut active_slot = ACTIVE_MIC_SLOT.lock();
        if let Some(previous) = active_slot.as_ref() {
            previous.request_stop();
            if !previous.wait_done(PREVIOUS_WORKER_WAIT) {
                return Err("Предыдущий поток виртуального микрофона ещё завершается".into());
            }
        }

        let shared = Arc::new(MicShared::new());
        let worker_shared = Arc::clone(&shared);
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<String, String>>();

        let thread_handle = std::thread::Builder::new()
            .name("virtual-mic-output".into())
            .spawn(move || {
                let _done = DoneGuard(Arc::clone(&worker_shared));
                let _com = match ComInitGuard::init_mta() {
                    Ok(guard) => guard,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("CoInitializeEx: {e}")));
                        return;
                    }
                };
                supervise_output(
                    OutputState {
                        running: &worker_shared.is_running,
                        ready: &worker_shared.ready,
                        queue: &worker_shared.queue,
                        clear_epoch: &worker_shared.clear_epoch,
                    },
                    init_tx,
                    |started| Self::run_loop(&worker_shared, started),
                    |delay| worker_shared.wait_retry(delay),
                    Instant::now,
                );
            })
            .map_err(|e| format!("Не удалось запустить поток виртуального микрофона: {e}"))?;

        *active_slot = Some(Arc::clone(&shared));
        drop(active_slot);

        let device_name = init_rx.recv_timeout(Duration::from_secs(3)).map_err(|_| {
            shared.request_stop();
            thread_handle.thread().unpark();
            "Таймаут инициализации виртуального аудиокабеля".to_string()
        })??;

        Ok(Self {
            shared,
            thread_handle: Some(thread_handle),
            device_name,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    pub fn writer(&self) -> VirtualMicWriter {
        VirtualMicWriter {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn queue_pcm(&self, pcm_bytes: &[u8]) {
        if !self.ready() {
            return;
        }
        let mut q = self.shared.queue.lock();
        if self.ready() {
            push_pcm_to_queue(&mut q, pcm_bytes);
        }
    }

    pub fn clear(&self) {
        self.shared.clear();
    }

    fn run_loop(shared: &MicShared, started: impl FnOnce(String)) -> Result<(), String> {
        // SAFETY: COM инициализирован в MTA на этом потоке.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;

            let (_registration, changed) =
                crate::audio_capture::watch_output(&enumerator).map_err(|e| e.to_string())?;
            let (device, dev_name, cable_id) = find_virtual_cable_render_device(&enumerator)?;
            let (mut stream, active_fmt) = crate::audio_capture::RenderStream::open(
                &device,
                250_000,
                AudioOutputFormat::CANONICAL,
                |ptr| parse_wave_format(ptr),
            )
            .map_err(|e| e.to_string())?;

            if !shared.is_running.load(Ordering::Acquire) {
                return Err("Вывод звука остановлен".into());
            }
            changed.swap(false, Ordering::AcqRel);
            if default_output_conflicts(&cable_id, &read_default_output_id(&enumerator)) {
                return Err(
                    "Виртуальный кабель занят системным звуком. Выберите другой выход Windows на хосте."
                        .into(),
                );
            }

            let buffer_frames = stream
                .start("virtual-mic", false)
                .map_err(|e| format!("WASAPI start: {e}"))?;
            let _mmcss = MmcssGuard::enter("Audio");

            tracing::info!(
                "Виртуальный микрофон хоста запущен -> '{}' ({} Гц, {} кан.)",
                dev_name,
                active_fmt.sample_rate,
                active_fmt.channels
            );
            started(dev_name);
            let mut playback = crate::audio::Playback::default();
            let mut local_queue = VecDeque::with_capacity(MAX_QUEUE_BYTES);
            let mut seen_epoch = shared.clear_epoch.load(Ordering::Acquire);
            while shared.is_running.load(Ordering::Acquire) {
                match stream.wait_or_stop(shared.stop.as_ref()) {
                    WaitOutcome::StopRequested => break,
                    WaitOutcome::Failed => {
                        let _ = stream.stop();
                        return Err("Ошибка ожидания события виртуального микрофона".into());
                    }
                    WaitOutcome::AudioReady | WaitOutcome::Timeout => {}
                }
                if !shared.is_running.load(Ordering::Acquire) {
                    break;
                }
                if changed.swap(false, Ordering::AcqRel)
                    && default_output_conflicts(&cable_id, &read_default_output_id(&enumerator))
                {
                    let _ = stream.stop();
                    return Err("Виртуальный кабель занят системным звуком".into());
                }
                let padding = stream
                    .padding()
                    .map_err(|e| format!("GetCurrentPadding: {e}"))?;
                let available = buffer_frames.saturating_sub(padding);
                if available > 0 {
                    drain_shared_queue(
                        &shared.queue,
                        &shared.clear_epoch,
                        &mut seen_epoch,
                        &mut local_queue,
                    );
                    let n = playback.render(
                        &mut local_queue,
                        available,
                        padding,
                        active_fmt.sample_rate,
                        Instant::now(),
                    );
                    if n > 0 {
                        stream
                            .write(n, |dst| {
                                write_pcm_frames(&mut playback.samples, dst, active_fmt);
                            })
                            .map_err(|e| format!("WASAPI render: {e}"))?;
                    }
                }
            }

            let _ = stream.stop();
            Ok(())
        }
    }
}

impl Drop for VirtualMicPlayer {
    fn drop(&mut self) {
        self.shared.request_stop();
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
        let clear_epoch = AtomicU64::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut attempts = 0;
        let mut waits = Vec::new();
        let base = Instant::now();
        supervise_output(
            OutputState {
                running: &running,
                ready: &ready,
                queue: &queue,
                clear_epoch: &clear_epoch,
            },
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
            || base,
        );
        assert_eq!(rx.into_iter().collect::<Vec<_>>(), [Ok("cable".into())]);
        assert_eq!(waits, [250, 500]);
        assert_eq!(attempts, 3);
        assert!(!ready.load(Ordering::Acquire));
    }

    #[test]
    fn backoff_resets_after_stable_session() {
        let running = AtomicBool::new(true);
        let ready = AtomicBool::new(false);
        let queue = Mutex::new(VecDeque::new());
        let clear_epoch = AtomicU64::new(0);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut attempts = 0;
        let mut waits = Vec::new();
        let clock = std::cell::Cell::new(Instant::now());
        supervise_output(
            OutputState {
                running: &running,
                ready: &ready,
                queue: &queue,
                clear_epoch: &clear_epoch,
            },
            tx,
            |started| {
                attempts += 1;
                match attempts {
                    1 => {
                        started("cable".into());
                        Err("glitch-1".into())
                    }
                    2 => Err("glitch-2".into()),
                    3 => {
                        started("cable".into());
                        clock.set(clock.get() + STABLE_SESSION_DURATION);
                        Err("later-unplug".into())
                    }
                    _ => {
                        running.store(false, Ordering::Release);
                        Ok(())
                    }
                }
            },
            |delay| waits.push(delay.as_millis()),
            || clock.get(),
        );
        assert_eq!(waits, [250, 500, 250]);
    }

    #[test]
    fn push_pcm_to_queue_bounds_single_large_chunk_and_preserves_reserve() {
        let mut queue = VecDeque::new();
        let large = vec![0xAAu8; MAX_QUEUE_BYTES + 4096];
        push_pcm_to_queue(&mut queue, &large);
        assert_eq!(queue.len(), MAX_QUEUE_BYTES);

        push_pcm_to_queue(&mut queue, &[0xBBu8; 4000]);
        assert_eq!(queue.len(), MAX_QUEUE_BYTES);
        assert_eq!(queue.back(), Some(&0xBB));
    }

    #[test]
    fn default_output_conflict_allows_unrelated_or_missing_default() {
        assert!(default_output_conflicts(
            "cable-id",
            &Ok::<_, ()>(Some("cable-id".to_string()))
        ));
        assert!(!default_output_conflicts(
            "cable-id",
            &Ok::<_, ()>(Some("speakers-id".to_string()))
        ));
        assert!(!default_output_conflicts("cable-id", &Ok::<_, ()>(None)));
        assert!(default_output_conflicts("cable-id", &Err(())));
    }

    #[test]
    fn writer_stops_accepting_pcm_when_not_ready_or_cleared() {
        let shared = Arc::new(MicShared::new());
        let writer = VirtualMicWriter {
            shared: Arc::clone(&shared),
        };
        writer.queue_pcm(&[1, 2, 3, 4]);
        assert!(shared.queue.lock().is_empty());

        shared.ready.store(true, Ordering::Release);
        writer.queue_pcm(&[1, 2, 3, 4]);
        let mut local = VecDeque::new();
        let mut seen_epoch = 0;
        drain_shared_queue(
            &shared.queue,
            &shared.clear_epoch,
            &mut seen_epoch,
            &mut local,
        );
        assert_eq!(local.len(), 4);

        writer.clear();
        drain_shared_queue(
            &shared.queue,
            &shared.clear_epoch,
            &mut seen_epoch,
            &mut local,
        );
        assert!(local.is_empty());

        shared.request_stop();
        writer.queue_pcm(&[5, 6, 7, 8]);
        assert!(shared.queue.lock().is_empty());
    }

    #[test]
    fn wait_done_ignores_spurious_notify_until_marked_done() {
        let shared = Arc::new(MicShared::new());
        let notifier = Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            notifier.done_cvar.notify_all();
        });
        assert!(!shared.wait_done(Duration::from_millis(40)));
        handle.join().unwrap();

        let finisher = Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            finisher.mark_done();
        });
        assert!(shared.wait_done(Duration::from_millis(500)));
        handle.join().unwrap();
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
