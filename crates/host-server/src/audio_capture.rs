//! # Windows WASAPI System Audio Loopback Capture
//!
//! Захватывает весь системный звук хоста (игры, браузер, системные звуки)
//! напрямую из аудиовыхода Windows через WASAPI Loopback без сторонних виртуальных кабелей.
//! Преобразует аудио в компактный 16-битный PCM стерео поток (48 кГц) с ультранизкой задержкой (~5-10 мс).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

pub type AudioCallback = Box<dyn FnMut(&[u8], u64) + Send>;

pub struct WasapiAudioCapture {
    is_running: Arc<AtomicBool>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiAudioCapture {
    /// Запуск фонового потока захвата звука Windows
    pub fn start<F>(mut callback: F) -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnMut(&[u8], u64) + Send + 'static,
    {
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_clone = Arc::clone(&is_running);

        let thread_handle = std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }

                if let Err(e) = Self::run_capture_loop(&is_running_clone, &mut callback) {
                    tracing::warn!("Цикл захвата аудио WASAPI завершен с ошибкой: {:?}", e);
                }

                unsafe {
                    CoUninitialize();
                }
            })?;

        Ok(Self {
            is_running,
            thread_handle: Some(thread_handle),
        })
    }

    fn run_capture_loop<F>(
        is_running: &AtomicBool,
        callback: &mut F,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnMut(&[u8], u64),
    {
        unsafe {
            // 1. Получаем Device Enumerator для аудиоустройств
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            // 2. Получаем стандартное устройство вывода (Default Audio Render Endpoint)
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;

            // 3. Активируем IAudioClient
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            // 4. Получаем формат микшера Windows
            let pwfx_ptr = audio_client.GetMixFormat()?;
            let pwfx = &*pwfx_ptr;

            let sample_rate = pwfx.nSamplesPerSec;
            let channels = pwfx.nChannels;
            let bits_per_sample = pwfx.wBitsPerSample;

            tracing::info!(
                "WASAPI Loopback: устройство аудио подключено ({} Гц, {} каналов, {} бит)",
                sample_rate,
                channels,
                bits_per_sample
            );

            // Буфер на 20 мс (200 000 сотен наносекунд = 20 мс)
            let buffer_duration = 200_000i64;

            let init_res = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                buffer_duration,
                0,
                pwfx_ptr,
                None,
            );

            let is_float = if pwfx.wFormatTag == 1 {
                false // WAVE_FORMAT_PCM
            } else if pwfx.wFormatTag == 3 {
                true // WAVE_FORMAT_IEEE_FLOAT
            } else if pwfx.wFormatTag == 0xFFFE {
                // WAVE_FORMAT_EXTENSIBLE: data1 == 3 для IEEE_FLOAT
                let ext = &*(pwfx_ptr as *const WAVEFORMATEXTENSIBLE);
                ext.SubFormat.data1 == 3
            } else {
                false
            };

            // SAFETY: Освобождаем память WAVEFORMATEX в куче COM до проверки возможных ошибок
            CoTaskMemFree(Some(pwfx_ptr as *const _ as *const _));
            init_res?;

            let capture_client: IAudioCaptureClient = audio_client.GetService()?;
            audio_client.Start()?;

            tracing::info!("WASAPI Loopback захват звука успешно запущен!");

            let mut pcm_i16_buf: Vec<i16> = Vec::with_capacity(4096);
            let start_instant = Instant::now();
            let ch_count = channels.max(1) as usize;

            while is_running.load(Ordering::Relaxed) {
                // Опрашиваем аудио каждые 5 мс для минимальной задержки
                std::thread::sleep(Duration::from_millis(5));

                let mut packet_size = capture_client.GetNextPacketSize()?;
                while packet_size > 0 {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut frames_available = 0u32;
                    let mut flags = 0u32;

                    let hr = capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut frames_available,
                        &mut flags,
                        None,
                        None,
                    );

                    if hr.is_err() {
                        break;
                    }

                    if frames_available > 0 && !data_ptr.is_null() {
                        let frames = frames_available as usize;
                        pcm_i16_buf.clear();

                        if flags & 1 != 0 {
                            // AUDCLNT_BUFFERFLAGS_SILENT — тишина (стерео)
                            pcm_i16_buf.resize(frames * 2, 0);
                        } else if is_float {
                            let float_slice = std::slice::from_raw_parts(
                                data_ptr as *const f32,
                                frames * ch_count,
                            );
                            for frame in float_slice.chunks_exact(ch_count) {
                                let l = (frame[0].clamp(-1.0, 1.0) * 32767.0) as i16;
                                let r = if ch_count >= 2 {
                                    (frame[1].clamp(-1.0, 1.0) * 32767.0) as i16
                                } else {
                                    l
                                };
                                pcm_i16_buf.push(l);
                                pcm_i16_buf.push(r);
                            }
                        } else if bits_per_sample == 16 {
                            let i16_slice = std::slice::from_raw_parts(
                                data_ptr as *const i16,
                                frames * ch_count,
                            );
                            for frame in i16_slice.chunks_exact(ch_count) {
                                let l = frame[0];
                                let r = if ch_count >= 2 { frame[1] } else { l };
                                pcm_i16_buf.push(l);
                                pcm_i16_buf.push(r);
                            }
                        } else if bits_per_sample == 32 {
                            let i32_slice = std::slice::from_raw_parts(
                                data_ptr as *const i32,
                                frames * ch_count,
                            );
                            for frame in i32_slice.chunks_exact(ch_count) {
                                let l = (frame[0] >> 16) as i16;
                                let r = if ch_count >= 2 {
                                    (frame[1] >> 16) as i16
                                } else {
                                    l
                                };
                                pcm_i16_buf.push(l);
                                pcm_i16_buf.push(r);
                            }
                        } else if bits_per_sample == 24 {
                            let byte_slice = std::slice::from_raw_parts(
                                data_ptr as *const u8,
                                frames * ch_count * 3,
                            );
                            for frame in byte_slice.chunks_exact(ch_count * 3) {
                                let l = i16::from_le_bytes([frame[1], frame[2]]);
                                let r = if ch_count >= 2 {
                                    i16::from_le_bytes([frame[4], frame[5]])
                                } else {
                                    l
                                };
                                pcm_i16_buf.push(l);
                                pcm_i16_buf.push(r);
                            }
                        }

                        if !pcm_i16_buf.is_empty() {
                            let timestamp_us = start_instant.elapsed().as_micros() as u64;

                            // SAFETY: pcm_i16_buf — непрерывный вектор i16. Приведение к &[u8] валидно на x86_64 Little-Endian
                            let byte_slice = std::slice::from_raw_parts(
                                pcm_i16_buf.as_ptr() as *const u8,
                                pcm_i16_buf.len() * std::mem::size_of::<i16>(),
                            );
                            callback(byte_slice, timestamp_us);
                        }
                    }

                    let _ = capture_client.ReleaseBuffer(frames_available);
                    packet_size = capture_client.GetNextPacketSize()?;
                }
            }

            let _ = audio_client.Stop();
        }

        Ok(())
    }
}

impl Drop for WasapiAudioCapture {
    fn drop(&mut self) {
        self.is_running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}
