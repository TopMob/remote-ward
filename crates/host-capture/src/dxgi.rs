use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::error::CaptureError;

/// Информация о видеокарте
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub index: u32,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_video_memory: usize,
}

/// Внутренний RAII-guard для вызова `IDXGIOutputDuplication::ReleaseFrame()`.
/// Объявляется последним полем в `AcquiredFrame`, гарантируя, что COM-ссылка `ID3D11Texture2D`
/// будет освобождена строго ДО вызова `ReleaseFrame()` согласно контракту DXGI Desktop Duplication.
struct ReleaseFrameGuard<'a>(&'a IDXGIOutputDuplication);

impl Drop for ReleaseFrameGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.0` валиден в течение `'a` и владеет захваченным кадром.
        // Все COM-ссылки на поверхность кадра внутри `AcquiredFrame` освобождаются до этого Drop.
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// RAII-обёртка над захваченным кадром.
/// При выходе из области видимости сначала освобождает COM-ссылку `texture`,
/// а затем автоматически освобождает кадр в DXGI через `ReleaseFrame()`.
pub struct AcquiredFrame<'a> {
    pub texture: ID3D11Texture2D,
    pub info: DXGI_OUTDUPL_FRAME_INFO,
    pub acquired_at: Instant,
    _release_guard: ReleaseFrameGuard<'a>,
}

pub struct DxgiCapturer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub duplication: Option<IDXGIOutputDuplication>,
    pub width: u32,
    pub height: u32,
    pub adapter_index: u32,
    pub output_index: u32,
}

impl DxgiCapturer {
    fn create_d3d11_device(
        adapter: &IDXGIAdapter1,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;

        // SAFETY: `adapter` — валидный COM-объект IDXGIAdapter1, выходные указатели привязаны к локальным Option.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )?;
        }

        let device = device_opt.ok_or_else(|| {
            CaptureError::InitializationFailed("D3D11 device creation returned null".into())
        })?;
        let context = context_opt.ok_or_else(|| {
            CaptureError::InitializationFailed(
                "D3D11 immediate context creation returned null".into(),
            )
        })?;

        let multithread = context.cast::<ID3D11Multithread>()?;
        // SAFETY: The newly created context has not yet been shared.
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                return Err(CaptureError::InitializationFailed(
                    "unprotected DXGI context".into(),
                ));
            }
        }

        Ok((device, context))
    }
    /// Получить список всех доступных GPU-адаптеров
    pub fn enumerate_adapters() -> Result<Vec<AdapterInfo>, CaptureError> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut list = Vec::new();
        let mut index = 0;

        while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
            let desc = unsafe { adapter.GetDesc1()? };

            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let description = String::from_utf16_lossy(&desc.Description[..len]);

            list.push(AdapterInfo {
                index,
                description,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_video_memory: desc.DedicatedVideoMemory,
            });
            index += 1;
        }

        Ok(list)
    }

    /// Инициализация захвата для указанного GPU (по умолчанию 0 или дискретная карта) и монитора (по умолчанию 0)
    pub fn new(adapter_index: u32, output_index: u32) -> Result<Self, CaptureError> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let adapter: IDXGIAdapter1 = unsafe {
            factory
                .EnumAdapters1(adapter_index)
                .map_err(|_| CaptureError::NoAdapterFound)?
        };

        let output: IDXGIOutput = unsafe {
            adapter
                .EnumOutputs(output_index)
                .map_err(|_| CaptureError::OutputNotFound(output_index))?
        };

        let output_desc = unsafe { output.GetDesc()? };
        let width = (output_desc.DesktopCoordinates.right - output_desc.DesktopCoordinates.left)
            .unsigned_abs();
        let height = (output_desc.DesktopCoordinates.bottom - output_desc.DesktopCoordinates.top)
            .unsigned_abs();

        let (device, context) = Self::create_d3d11_device(&adapter)?;

        let output1: IDXGIOutput1 = output.cast()?;
        // SAFETY: `output1` и `device` принадлежат одному адаптеру и валидны.
        let duplication = unsafe { output1.DuplicateOutput(&device)? };

        tracing::info!(
            "DXGI Capturer успешно создан: {}x{}, адаптер #{}, монитор #{}",
            width,
            height,
            adapter_index,
            output_index
        );

        Ok(Self {
            device,
            context,
            duplication: Some(duplication),
            width,
            height,
            adapter_index,
            output_index,
        })
    }

    /// Попытка пересоздать дубликатор при потере контекста (DXGI_ERROR_ACCESS_LOST / TDR)
    pub fn recreate(&mut self) -> Result<(), CaptureError> {
        tracing::warn!("Пересоздание DXGI Desktop Duplication...");
        // Обязательно освобождаем старый IDXGIOutputDuplication ДО вызова DuplicateOutput,
        // иначе DXGI отклонит повторное дублирование того же выхода.
        self.duplication = None;

        // SAFETY: `CreateDXGIFactory1` и перебор адаптеров/выходов безопасны.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let adapter: IDXGIAdapter1 = unsafe {
            factory
                .EnumAdapters1(self.adapter_index)
                .map_err(|_| CaptureError::NoAdapterFound)?
        };
        let output: IDXGIOutput = unsafe {
            adapter
                .EnumOutputs(self.output_index)
                .map_err(|_| CaptureError::OutputNotFound(self.output_index))?
        };
        if let Ok(output_desc) = unsafe { output.GetDesc() } {
            self.width = (output_desc.DesktopCoordinates.right
                - output_desc.DesktopCoordinates.left)
                .unsigned_abs();
            self.height = (output_desc.DesktopCoordinates.bottom
                - output_desc.DesktopCoordinates.top)
                .unsigned_abs();
        }

        // Проверяем потерю D3D11 устройства (TDR / DXGI_ERROR_DEVICE_REMOVED) и при необходимости пересоздаём его.
        // SAFETY: `self.device` — валидный COM-интерфейс ID3D11Device.
        if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
            tracing::warn!(
                "Обнаружен сброс D3D11 устройства (GetDeviceRemovedReason: {:?}), пересоздаём ID3D11Device/Context...",
                reason
            );
            let (new_device, new_context) = Self::create_d3d11_device(&adapter)?;
            self.device = new_device;
            self.context = new_context;
        }

        let output1: IDXGIOutput1 = output.cast()?;
        // SAFETY: Прежний `self.duplication` уже сброшен в `None`, устройство `self.device` валидно.
        let duplication = unsafe { output1.DuplicateOutput(&self.device)? };
        self.duplication = Some(duplication);

        tracing::info!(
            "DXGI Desktop Duplication успешно пересоздан ({}x{})",
            self.width,
            self.height
        );
        Ok(())
    }

    /// Захват следующего кадра с таймаутом
    pub fn acquire_frame(&self, timeout_ms: u32) -> Result<AcquiredFrame<'_>, CaptureError> {
        let duplication = self.duplication.as_ref().ok_or(CaptureError::AccessLost)?;
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource_opt: Option<IDXGIResource> = None;

        // SAFETY: `duplication` валиден, передаём указатели на локальные out-параметры.
        let res =
            unsafe { duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt) };

        if let Err(e) = res {
            let hr = e.code();
            if hr == DXGI_ERROR_WAIT_TIMEOUT {
                return Err(CaptureError::Timeout(timeout_ms));
            } else if hr == DXGI_ERROR_ACCESS_LOST
                || hr == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED
                || hr == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_RESET
            {
                return Err(CaptureError::AccessLost);
            } else if hr == DXGI_ERROR_MODE_CHANGE_IN_PROGRESS {
                return Err(CaptureError::ModeChanged);
            } else {
                return Err(CaptureError::Windows(e));
            }
        }

        // Guard создаётся сразу после успешного AcquireNextFrame, чтобы гарантировать вызов
        // ReleaseFrame() на ЛЮБОМ пути возврата Err (null resource или ошибка cast).
        let release_guard = ReleaseFrameGuard(duplication);
        let texture: ID3D11Texture2D = {
            let resource = resource_opt.ok_or_else(|| {
                CaptureError::AcquireFailed("Desktop resource was null on acquire".into())
            })?;
            resource.cast()?
        };

        Ok(AcquiredFrame {
            texture,
            info: frame_info,
            acquired_at: Instant::now(),
            _release_guard: release_guard,
        })
    }
}
