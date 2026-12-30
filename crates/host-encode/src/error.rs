use thiserror::Error;

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("unsupported encode configuration: {0}")]
    Unsupported(&'static str),
    #[error("Ошибка преобразования кадра в NV12: {0}")]
    Conversion(#[source] Box<EncodeError>),
    #[error("encoder busy")]
    Busy,
    #[error("encoder timed out: {0}")]
    Timeout(&'static str),
    #[error("capture device unavailable")]
    DeviceLost,
    #[error("encoder worker stopped")]
    WorkerStopped,
    #[error("cannot start encoder worker: {0}")]
    WorkerStart(std::io::Error),
    #[error("Ошибка Windows API: {0}")]
    Windows(#[from] windows::core::Error),

    #[error("Аппаратный энкодер для кодека {0:?} не найден")]
    EncoderNotFound(core_protocol::VideoCodec),

    #[error("Не удалось настроить конфигурацию энкодера NVENC: {0}")]
    MediaTypeConfigFailed(String),

    #[error("Ошибка при передаче входного кадра в NVENC: {0}")]
    ProcessInputFailed(String),

    #[error("Ошибка при получении сжатого битового потока NVENC: {0}")]
    ProcessOutputFailed(String),
}
