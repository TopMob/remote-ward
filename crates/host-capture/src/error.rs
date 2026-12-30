use thiserror::Error;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("Ошибка Windows API: {0}")]
    Windows(#[from] windows::core::Error),

    #[error("Не найден подходящий видеоадаптер (GPU)")]
    NoAdapterFound,

    #[error("Не найден монитор/выход дисплея с индексом {0}")]
    OutputNotFound(u32),

    #[error("Таймаут ожидания нового кадра ({0} мс) — изображение не изменилось")]
    Timeout(u32),

    #[error("Доступ к захвату потерян (DXGI_ERROR_ACCESS_LOST) — требуется переинициализация")]
    AccessLost,

    #[error("Режим дисплея был изменен")]
    ModeChanged,

    #[error("Потеряно графическое устройство D3D11 (HRESULT 0x{hresult:08X})")]
    DeviceLost { hresult: i32 },

    #[error("Захват DXGI не поддерживается для выбранного адаптера или выхода (HRESULT 0x{hresult:08X})")]
    Unsupported { hresult: i32 },

    #[error("Отказано в доступе к захвату рабочего стола (HRESULT 0x{hresult:08X})")]
    PermissionDenied { hresult: i32 },

    #[error("Дублирование рабочего стола временно недоступно (HRESULT 0x{hresult:08X})")]
    NotCurrentlyAvailable { hresult: i32 },

    #[error("Сессия рабочего стола отключена (HRESULT 0x{hresult:08X})")]
    SessionDisconnected { hresult: i32 },

    #[error("Ошибка инициализации захвата: {0}")]
    InitializationFailed(String),

    #[error("Ошибка захвата кадра: {0}")]
    AcquireFailed(String),
}
