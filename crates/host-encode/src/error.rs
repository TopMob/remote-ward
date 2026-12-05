use thiserror::Error;

#[derive(Debug, Error)]
pub enum EncodeError {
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
