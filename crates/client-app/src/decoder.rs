use core_protocol::VideoCodec;
use std::time::Instant;
use thiserror::Error;
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFCreateAlignedMemoryBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown,
    MFStartup, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

const CLSID_CMSH264DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
const CLSID_MSH265DECODER_MFT: GUID = GUID::from_u128(0x420a51a3_d601_46cf_ac41_371b7b122956);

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

/// Аппаратный декодер видеокадров на базе Windows Media Foundation MFT (Intel QuickSync / Direct3D)
pub struct MftVideoDecoder {
    decoder: Option<IMFTransform>,
    width: u32,
    height: u32,
    stride: u32,
    fps: u32,
    codec: VideoCodec,
    output_stream_id: u32,
    frame_count: u64,
    reusable_in_sample: Option<IMFSample>,
    reusable_in_buffer: Option<IMFMediaBuffer>,
    reusable_in_cap: u32,
    reusable_out_sample: Option<IMFSample>,
    reusable_out_buffer: Option<IMFMediaBuffer>,
    reusable_out_cap: u32,
}

/// Выбирает нативный выходной тип NV12 из доступных типов самого MFT (сохраняет stride, размер сэмпла и атрибуты)
fn configure_nv12_output_type(
    decoder: &IMFTransform,
    stream_id: u32,
    width: &mut u32,
    height: &mut u32,
    stride: &mut u32,
) -> Result<(), DecodeError> {
    for idx in 0..32u32 {
        // SAFETY: decoder — валидный инициализированный IMFTransform с установленным input type.
        let avail_res = unsafe { decoder.GetOutputAvailableType(stream_id, idx) };
        let avail_type = match avail_res {
            Ok(t) => t,
            Err(_) => break,
        };

        let subtype = unsafe { avail_type.GetGUID(&MF_MT_SUBTYPE) };
        if subtype == Ok(MFVideoFormat_NV12) {
            if let Ok(new_size) = unsafe { avail_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
                let w = (new_size >> 32) as u32;
                let h = (new_size & 0xFFFF_FFFF) as u32;
                if w > 0 && h > 0 {
                    *width = w;
                    *height = h;
                }
            }
            *stride = match unsafe { avail_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
                Ok(raw) => {
                    let abs_stride = (raw as i32).unsigned_abs();
                    if abs_stride >= *width {
                        abs_stride
                    } else {
                        *width
                    }
                }
                Err(_) => *width,
            };
            unsafe {
                decoder.SetOutputType(stream_id, &avail_type, 0)?;
            }
            return Ok(());
        }
    }

    // Резервный вариант, если MFT не перечислил NV12 явно
    // SAFETY: Создаём стандартный тип вывода NV12 с заданным размером кадра.
    unsafe {
        let output_type: IMFMediaType = MFCreateMediaType()?;
        let frame_size = ((*width as u64) << 32) | (*height as u64);
        output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        output_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        decoder.SetOutputType(stream_id, &output_type, 0)?;
    }
    *stride = *width;
    Ok(())
}

impl MftVideoDecoder {
    #[inline]
    fn decoder(&self) -> &IMFTransform {
        self.decoder
            .as_ref()
            .expect("MftVideoDecoder: decoder is None")
    }
    /// Проверка доступности системного декодера MFT для данного кодека
    pub fn is_codec_supported(codec: VideoCodec) -> bool {
        let clsid = match codec {
            VideoCodec::H264 => CLSID_CMSH264DECODER_MFT,
            VideoCodec::HEVC => CLSID_MSH265DECODER_MFT,
        };

        std::thread::spawn(move || unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
            let supported = if mf_ok {
                let res: Result<IMFTransform, _> =
                    CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER);
                res.is_ok()
            } else {
                false
            };
            if mf_ok {
                let _ = MFShutdown();
            }
            if com_ok {
                CoUninitialize();
            }
            supported
        })
        .join()
        .unwrap_or(false)
    }

    /// Список аппаратно поддерживаемых кодеков на текущей системе клиента
    pub fn supported_codecs() -> Vec<VideoCodec> {
        let mut list = Vec::new();
        // Приоритет HEVC (если установлен кодек)
        if Self::is_codec_supported(VideoCodec::HEVC) {
            list.push(VideoCodec::HEVC);
        }
        // H.264 доступен всегда во всех версиях Windows
        if Self::is_codec_supported(VideoCodec::H264) {
            list.push(VideoCodec::H264);
        }
        if list.is_empty() {
            list.push(VideoCodec::H264);
        }
        list
    }

    pub fn new(mut width: u32, mut height: u32, codec: VideoCodec) -> Result<Self, DecodeError> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, 0)?;
        }

        let clsid = match codec {
            VideoCodec::H264 => CLSID_CMSH264DECODER_MFT,
            VideoCodec::HEVC => CLSID_MSH265DECODER_MFT,
        };

        let decoder: IMFTransform =
            unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)? };

        // Включаем режим минимальной задержки (Low-Latency Mode)
        const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
            GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
        if let Ok(codec_api) = decoder.cast::<ICodecAPI>() {
            let var = VARIANT::from(1u32);
            match unsafe { codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &var) } {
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

        let input_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        let frame_size = ((width as u64) << 32) | (height as u64);
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &input_subtype)?;
            input_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            decoder.SetInputType(0, &input_type, 0)?;
        }

        // 2. Выбираем нативный выходной тип NV12 из доступных типов самого MFT
        let mut stride = width;
        configure_nv12_output_type(&decoder, 0, &mut width, &mut height, &mut stride)?;

        // 3. Уведомляем MFT о начале стриминга (требуется некоторым драйверным и встроенным декодерам)
        // SAFETY: decoder полностью настроен (input + output типы заданы).
        unsafe {
            let _ = decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        tracing::info!(
            "Аппаратный декодер Media Foundation MFT ({:?}) успешно настроен: {}x{} (stride={})",
            codec,
            width,
            height,
            stride
        );

        Ok(Self {
            decoder: Some(decoder),
            width,
            height,
            stride,
            fps: 60,
            codec,
            output_stream_id: 0,
            frame_count: 0,
            reusable_in_sample: None,
            reusable_in_buffer: None,
            reusable_in_cap: 0,
            reusable_out_sample: None,
            reusable_out_buffer: None,
            reusable_out_cap: 0,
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
        unsafe {
            let _ = self.decoder().ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    fn pull_output_into(
        &mut self,
        t0: Instant,
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32, u64)>, DecodeError> {
        self.pull_output_attempts_into(t0, out_buf, 0)
    }

    fn pull_output_attempts_into(
        &mut self,
        t0: Instant,
        out_buf: &mut Vec<u8>,
        attempts: usize,
    ) -> Result<Option<(u32, u32, u64)>, DecodeError> {
        if attempts >= 3 {
            return Ok(None);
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
            let row_stride = self.stride.max(self.width) as usize;
            let min_nv12_size = row_stride
                .saturating_mul(self.height as usize)
                .saturating_mul(3)
                / 2;
            let buffer_size = (stream_info.cbSize as usize).max(min_nv12_size) as u32;

            if self.reusable_out_sample.is_none() || self.reusable_out_cap < buffer_size {
                // SAFETY: Создаём выровненный выходной буфер нужного размера и привязываем к IMFSample.
                unsafe {
                    let output_sample: IMFSample = MFCreateSample()?;
                    let output_buffer: IMFMediaBuffer = if stream_info.cbAlignment > 0 {
                        MFCreateAlignedMemoryBuffer(buffer_size, stream_info.cbAlignment)?
                    } else {
                        MFCreateMemoryBuffer(buffer_size)?
                    };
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
            let output_sample = self.reusable_out_sample.clone().unwrap();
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
                configure_nv12_output_type(
                    &dec,
                    self.output_stream_id,
                    &mut self.width,
                    &mut self.height,
                    &mut self.stride,
                )?;
                self.reusable_out_buffer = None;
                self.reusable_out_sample = None;
                self.reusable_out_cap = 0;
                return self.pull_output_attempts_into(t0, out_buf, attempts + 1);
            }
            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            return Err(DecodeError::ProcessOutputFailed(format!("{:?}", e)));
        }

        let sample = match output_sample {
            Some(s) => s,
            None => return Ok(None),
        };

        // SAFETY: sample валиден; ConvertToContiguousBuffer и Lock/Unlock спарены в одном блоке.
        let media_buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut buf_ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        unsafe {
            media_buffer.Lock(&mut buf_ptr, None, Some(&mut cur_len))?;
        }

        // Копируем в переиспользуемый выходной буфер (с упаковкой stride -> width при наличии выравнивания строк)
        let slice = unsafe { std::slice::from_raw_parts(buf_ptr as *const u8, cur_len as usize) };
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = (self.stride as usize).max(w);
        let tight_size = w * h * 3 / 2;
        let min_strided = stride * h + stride * (h / 2);

        if stride == w || slice.len() < min_strided {
            out_buf.clear();
            out_buf.extend_from_slice(slice);
        } else {
            out_buf.clear();
            out_buf.reserve(tight_size);
            for row in 0..h {
                let start = row * stride;
                out_buf.extend_from_slice(&slice[start..start + w]);
            }
            let uv_base = stride * h;
            for row in 0..(h / 2) {
                let start = uv_base + row * stride;
                out_buf.extend_from_slice(&slice[start..start + w]);
            }
        }

        unsafe {
            let _ = media_buffer.Unlock();
        }

        let latency_us = t0.elapsed().as_micros() as u64;

        Ok(Some((self.width, self.height, latency_us)))
    }

    /// Подача сжатых данных NAL и декодирование в предоставленный буфер (Zero-Allocation)
    pub fn decode_into(
        &mut self,
        compressed_nal: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32, u64)>, DecodeError> {
        let t0 = Instant::now();

        let needed_len = compressed_nal.len() as u32;
        if self.reusable_in_sample.is_none() || self.reusable_in_cap < needed_len {
            let cap = needed_len.max(64 * 1024);
            let sample: IMFSample = unsafe { MFCreateSample()? };
            let buffer = unsafe { MFCreateMemoryBuffer(cap)? };
            unsafe {
                sample.AddBuffer(&buffer)?;
            }
            self.reusable_in_sample = Some(sample);
            self.reusable_in_buffer = Some(buffer);
            self.reusable_in_cap = cap;
        }
        let sample = self.reusable_in_sample.clone().unwrap();
        let buffer = self.reusable_in_buffer.clone().unwrap();

        unsafe {
            let mut ptr = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))?;
            std::ptr::copy_nonoverlapping(compressed_nal.as_ptr(), ptr, compressed_nal.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(needed_len)?;

            // Устанавливаем метку времени (в 100-нс интервалах)
            let frame_dur = 10_000_000i64 / self.fps.max(1) as i64;
            let time_100ns = self.frame_count as i64 * frame_dur;
            let _ = sample.SetSampleTime(time_100ns);
            let _ = sample.SetSampleDuration(frame_dur);
        }
        self.frame_count += 1;

        // 2. Отправляем входной образец в MFT декодер
        let input_res = unsafe { self.decoder().ProcessInput(0, &sample, 0) };
        if let Err(e) = input_res {
            let _ = self.pull_output_into(t0, out_buf);
            let retry_res = unsafe { self.decoder().ProcessInput(0, &sample, 0) };
            if let Err(retry_err) = retry_res {
                self.flush();
                let last_res = unsafe { self.decoder().ProcessInput(0, &sample, 0) };
                if let Err(last_err) = last_res {
                    return Err(DecodeError::ProcessInputFailed(format!(
                        "{:?} (after retry: {:?}, initial: {:?})",
                        last_err, retry_err, e
                    )));
                }
            }
        }

        // 3. Получаем выходной декодированный кадр в out_buf
        self.pull_output_into(t0, out_buf)
    }

    /// Подача сжатых данных NAL и извлечение декодированного кадра (NV12)
    pub fn decode(&mut self, compressed_nal: &[u8]) -> Result<Option<DecodedFrame>, DecodeError> {
        let mut data = Vec::with_capacity((self.width * self.height * 3 / 2) as usize);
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
        // SAFETY: Все COM-интерфейсы Media Foundation обязаны быть освобождены ДО вызова MFShutdown()
        drop(self.reusable_in_buffer.take());
        drop(self.reusable_in_sample.take());
        drop(self.reusable_out_buffer.take());
        drop(self.reusable_out_sample.take());
        drop(self.decoder.take());
        unsafe {
            let _ = MFShutdown();
        }
    }
}
