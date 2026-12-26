//! Управление приватным виртуальным дисплеем (SudoVDA + Win32 DisplayConfig).
//!
//! Позволяет по команде клиента создать виртуальный монитор с точным разрешением
//! и герцовкой клиентского устройства, перевести рабочий стол только на этот
//! виртуальный дисплей (физические мониторы гаснут и уходят в сон) и гарантированно
//! восстановить исходную топологию при выключении, отключении клиента или краше.

mod shutdown;
mod snapshot;
pub use shutdown::ConsoleGuard;

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Devices::Display::{
    GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_0, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP,
    DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE, DISPLAYCONFIG_SOURCE_MODE,
    DISPLAYCONFIG_TARGET_MODE, DISPLAYCONFIG_VIDEO_SIGNAL_INFO, QDC_ALL_PATHS,
    QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, SDC_ALLOW_CHANGES, SDC_APPLY,
    SDC_TOPOLOGY_CLONE, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_INTERNAL,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};

const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = u32::MAX;
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LUID, POINTL,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

const FILE_DEVICE_UNKNOWN: u32 = 0x0000_0022;
const METHOD_BUFFERED: u32 = 0;
const FILE_ANY_ACCESS: u32 = 0;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

const IOCTL_ADD_VIRTUAL_DISPLAY: u32 =
    ctl_code(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_ANY_ACCESS);
const IOCTL_REMOVE_VIRTUAL_DISPLAY: u32 =
    ctl_code(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_ANY_ACCESS);
const IOCTL_SET_RENDER_ADAPTER: u32 =
    ctl_code(FILE_DEVICE_UNKNOWN, 0x802, METHOD_BUFFERED, FILE_ANY_ACCESS);
const IOCTL_DRIVER_PING: u32 =
    ctl_code(FILE_DEVICE_UNKNOWN, 0x888, METHOD_BUFFERED, FILE_ANY_ACCESS);
const IOCTL_GET_PROTOCOL_VERSION: u32 =
    ctl_code(FILE_DEVICE_UNKNOWN, 0x8FF, METHOD_BUFFERED, FILE_ANY_ACCESS);

// {e5bcc234-1e0c-418a-a0d4-ef8b7501414d} из sudovda-ioctl.h
const SUVDA_INTERFACE_GUID: GUID = GUID::from_values(
    0xe5bcc234,
    0x1e0c,
    0x418a,
    [0xa0, 0xd4, 0xef, 0x8b, 0x75, 0x01, 0x41, 0x4d],
);

// Фиксированный GUID виртуального монитора Remote-Ward для сохранения настроек в Windows
const REMOTE_WARD_MONITOR_GUID: GUID = GUID::from_values(
    0x7e4a9c12,
    0x3b18,
    0x4d62,
    [0x9f, 0x0a, 0x52, 0xe1, 0xb8, 0xc3, 0xd4, 0x01],
);

const SUDOVDA_MIN_WIDTH: u32 = 640;
const SUDOVDA_MAX_WIDTH: u32 = 7680;
const SUDOVDA_MIN_HEIGHT: u32 = 480;
const SUDOVDA_MAX_HEIGHT: u32 = 4320;
const SUDOVDA_MIN_HZ: u32 = 30;
const SUDOVDA_MAX_HZ: u32 = 500;
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);
const TOPOLOGY_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const TOPOLOGY_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct SuvdaProtocolVersion {
    major: u8,
    minor: u8,
    incremental: u8,
    test_build: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VirtualDisplayGetProtocolVersionOut {
    version: SuvdaProtocolVersion,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VirtualDisplayAddParams {
    width: u32,
    height: u32,
    refresh_rate: u32,
    monitor_guid: GUID,
    device_name: [u8; 14],
    serial_number: [u8; 14],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VirtualDisplayAddOut {
    adapter_luid: LUID,
    target_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VirtualDisplayRemoveParams {
    monitor_guid: GUID,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VirtualDisplaySetRenderAdapterParams {
    adapter_luid: LUID,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplaySpec {
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
}

impl VirtualDisplaySpec {
    /// Нормализует разрешение и частоту обновления в поддерживаемые SudoVDA пределы (чётные размеры).
    pub fn sanitized(width: u32, height: u32, refresh_rate: u32) -> Self {
        let w = (width.clamp(SUDOVDA_MIN_WIDTH, SUDOVDA_MAX_WIDTH)) & !1;
        let h = (height.clamp(SUDOVDA_MIN_HEIGHT, SUDOVDA_MAX_HEIGHT)) & !1;
        let hz = if refresh_rate == 0 {
            60
        } else {
            refresh_rate.clamp(SUDOVDA_MIN_HZ, SUDOVDA_MAX_HZ)
        };
        Self {
            width: w,
            height: h,
            refresh_rate: hz,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualOutputId {
    pub adapter_luid: LUID,
    pub target_id: u32,
}

impl VirtualOutputId {
    fn is_only_output(self, paths: &[DISPLAYCONFIG_PATH_INFO]) -> bool {
        paths.len() == 1
            && paths[0].flags & DISPLAYCONFIG_PATH_ACTIVE != 0
            && find_virtual_path(paths, self).is_some()
    }

    pub(crate) fn verify_capture(self, index: u32) -> Result<(), String> {
        if index != 0
            || !self.is_only_output(&query_display_config_snapshot(QDC_ONLY_ACTIVE_PATHS)?.paths)
        {
            return Err("Не подтверждён единственный активный приватный дисплей".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct DisplayTopologySnapshot {
    pub paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    pub modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyDisplayMode {
    Physical,
    VirtualActive,
}

pub trait PrivacyDisplayDriver: Send {
    fn create_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualOutputId, String>;
    fn remove_virtual_display(&mut self);
    fn preserve_display(&mut self) {}
    fn query_active_topology(&self) -> Result<DisplayTopologySnapshot, String>;
    fn query_all_paths(&self) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String>;
    fn apply_virtual_only(
        &self,
        target: VirtualOutputId,
        spec: VirtualDisplaySpec,
        all_paths: &[DISPLAYCONFIG_PATH_INFO],
    ) -> Result<(), String>;
    fn restore_topology(&self, snapshot: &DisplayTopologySnapshot) -> Result<(), String>;
}

struct OwnedHandle(HANDLE);

// SAFETY: Win32 device HANDLEs are kernel object references safe to send across threads;
// synchronized access is ensured by the keepalive thread lifecycle or Mutex.
unsafe impl Send for OwnedHandle {}
// SAFETY: Win32 synchronous DeviceIoControl on a non-overlapped handle is serialized by the kernel.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: `self.0` is an owned valid handle opened by CreateFileW.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct DevInfoGuard(HDEVINFO);

impl Drop for DevInfoGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was returned by SetupDiGetClassDevsW.
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
}

type StopSignal = (Mutex<bool>, Condvar);

fn keepalive(
    signal: &StopSignal,
    interval: Duration,
    mut ping: impl FnMut() -> Result<(), String>,
) {
    let (lock, cvar) = signal;
    let mut failed = false;
    loop {
        if *lock.lock().unwrap_or_else(|e| e.into_inner()) {
            break;
        }
        match ping() {
            Err(error) if !failed => {
                tracing::warn!(%error, "SudoVDA keepalive failed, retrying");
                failed = true;
            }
            Ok(()) if failed => {
                tracing::info!("SudoVDA keepalive recovered");
                failed = false;
            }
            _ => {}
        }
        let stop = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (stop, _) = cvar
            .wait_timeout_while(stop, interval, |stop| !*stop)
            .unwrap_or_else(|e| e.into_inner());
        if *stop {
            break;
        }
    }
}

struct ActiveSudoVdaSession {
    handle: Arc<OwnedHandle>,
    stop_signal: Arc<StopSignal>,
    keepalive_thread: Option<JoinHandle<()>>,
}

impl Drop for ActiveSudoVdaSession {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stop_signal;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.keepalive_thread.take() {
            let _ = handle.join();
        }
        let params = VirtualDisplayRemoveParams {
            monitor_guid: REMOTE_WARD_MONITOR_GUID,
        };
        if let Err(err) = ioctl_in_only(self.handle.0, IOCTL_REMOVE_VIRTUAL_DISPLAY, &params) {
            tracing::warn!("Не удалось удалить виртуальный дисплей SudoVDA: {}", err);
        }
    }
}

pub struct SudoVdaDriver {
    active_session: Option<ActiveSudoVdaSession>,
}

fn device_path(words: &[u32], returned: usize) -> Option<&[u16]> {
    let offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    if !returned.is_multiple_of(size_of::<u16>()) {
        return None;
    }
    let units: &[u16] = bytemuck::cast_slice(words);
    let path = units.get(offset / 2..returned / 2)?;
    let end = path.iter().position(|&unit| unit == 0)?;
    (end != 0).then_some(&path[..=end])
}

fn check_ioctl_output<O>(code: u32, returned: u32) -> Result<(), String> {
    let expected = size_of::<O>();
    if returned as usize != expected {
        return Err(format!(
            "DeviceIoControl(0x{code:08x}) returned {returned} bytes, expected {expected}"
        ));
    }
    Ok(())
}

impl SudoVdaDriver {
    pub fn new() -> Self {
        Self {
            active_session: None,
        }
    }

    fn open_device() -> Result<OwnedHandle, String> {
        // SAFETY: `SUVDA_INTERFACE_GUID` is a valid constant GUID.
        let dev_info = unsafe {
            SetupDiGetClassDevsW(
                Some(&SUVDA_INTERFACE_GUID),
                None,
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(|e| format!("SudoVDA драйвер не найден (SetupDiGetClassDevsW: {e})"))?;
        let _guard = DevInfoGuard(dev_info);

        let mut interface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };

        let mut index = 0u32;
        loop {
            // SAFETY: `dev_info` is valid and `interface_data.cbSize` is initialized.
            let enum_res = unsafe {
                SetupDiEnumDeviceInterfaces(
                    dev_info,
                    None,
                    &SUVDA_INTERFACE_GUID,
                    index,
                    &mut interface_data,
                )
            };
            if enum_res.is_err() {
                break;
            }
            index += 1;

            let mut required_bytes = 0u32;
            // SAFETY: First call queries required buffer size into `required_bytes`.
            let _ = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &interface_data,
                    None,
                    0,
                    Some(&mut required_bytes),
                    None,
                )
            };
            if required_bytes < std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
                continue;
            }

            let word_len = (required_bytes as usize).div_ceil(4);
            let mut detail_words = vec![u32::MAX; word_len];
            let detail_ptr = detail_words.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            // SAFETY: `detail_words` is 4-byte aligned and at least `required_bytes` long.
            unsafe {
                (*detail_ptr).cbSize =
                    std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            }

            let mut returned = 0;
            // SAFETY: Buffer fits `required_bytes` and `cbSize` matches SP_DEVICE_INTERFACE_DETAIL_DATA_W.
            let ok = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &interface_data,
                    Some(detail_ptr),
                    required_bytes,
                    Some(&mut returned),
                    None,
                )
            };
            if ok.is_err() || returned > required_bytes {
                continue;
            }

            let Some(path) = device_path(&detail_words, returned as usize) else {
                continue;
            };
            // SAFETY: The checked UTF-16 slice includes its NUL and stays alive throughout CreateFileW.
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            if let Ok(h) = handle {
                if !h.is_invalid() && h != INVALID_HANDLE_VALUE {
                    return Ok(OwnedHandle(h));
                }
            }
        }

        Err(
            "Драйвер виртуального монитора SudoVDA не установлен или не активен. \
             Установите SudoVDA (см. scripts/setup_sudovda.ps1) на сервере."
                .to_string(),
        )
    }

    fn verify_protocol(handle: HANDLE) -> Result<(), String> {
        let mut out = VirtualDisplayGetProtocolVersionOut {
            version: SuvdaProtocolVersion {
                major: 0,
                minor: 0,
                incremental: 0,
                test_build: 0,
            },
        };
        ioctl_out_only(handle, IOCTL_GET_PROTOCOL_VERSION, &mut out)?;
        if out.version.major != 0 || out.version.minor < 2 {
            return Err(format!(
                "Несовместимая версия протокола SudoVDA: {}.{}.{} (требуется 0.2 или новее в ветке 0.x)",
                out.version.major, out.version.minor, out.version.incremental
            ));
        }
        Ok(())
    }

    fn select_best_gpu_luid() -> Option<LUID> {
        // SAFETY: CreateDXGIFactory1 initializes a standard DXGI factory.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
        let mut best: Option<(u64, LUID)> = None;
        let mut idx = 0u32;
        // SAFETY: The factory is live and an out-of-range index ends enumeration.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            // SAFETY: The adapter remains owned during the descriptor query.
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let vram = desc.DedicatedVideoMemory as u64;
                if best.is_none_or(|(best_vram, _)| vram > best_vram) {
                    best = Some((vram, desc.AdapterLuid));
                }
            }
        }
        best.map(|(_, luid)| luid)
    }
}

impl Default for SudoVdaDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyDisplayDriver for SudoVdaDriver {
    fn create_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualOutputId, String> {
        if let Some(prev) = self.active_session.take() {
            drop(prev);
        }

        let handle = Arc::new(Self::open_device()?);
        Self::verify_protocol(handle.0)?;

        if let Some(gpu_luid) = Self::select_best_gpu_luid() {
            let adapter_params = VirtualDisplaySetRenderAdapterParams {
                adapter_luid: gpu_luid,
            };
            if let Err(err) = ioctl_in_only(handle.0, IOCTL_SET_RENDER_ADAPTER, &adapter_params) {
                tracing::debug!("SudoVDA SetRenderAdapter пропущен: {}", err);
            }
        }

        let mut params = VirtualDisplayAddParams {
            width: spec.width,
            height: spec.height,
            refresh_rate: spec.refresh_rate,
            monitor_guid: REMOTE_WARD_MONITOR_GUID,
            device_name: [0u8; 14],
            serial_number: [0u8; 14],
        };
        copy_ascii_field(&mut params.device_name, b"RemoteWardVDD");
        copy_ascii_field(&mut params.serial_number, b"RWVDD00000001");

        let mut out = VirtualDisplayAddOut {
            adapter_luid: LUID::default(),
            target_id: 0,
        };
        let returned = ioctl_in_out(handle.0, IOCTL_ADD_VIRTUAL_DISPLAY, &params, &mut out)?;
        let mut session = ActiveSudoVdaSession {
            handle,
            stop_signal: Arc::new((Mutex::new(false), Condvar::new())),
            keepalive_thread: None,
        };
        check_ioctl_output::<VirtualDisplayAddOut>(IOCTL_ADD_VIRTUAL_DISPLAY, returned)?;
        let ping_handle = Arc::clone(&session.handle);
        let ping_signal = Arc::clone(&session.stop_signal);
        let keepalive_thread = std::thread::Builder::new()
            .name("sudovda-keepalive".into())
            .spawn(move || {
                keepalive(&ping_signal, KEEPALIVE_INTERVAL, || {
                    ioctl_empty(ping_handle.0, IOCTL_DRIVER_PING)
                });
            })
            .map_err(|e| format!("Не удалось запустить поток keepalive SudoVDA: {e}"))?;

        session.keepalive_thread = Some(keepalive_thread);
        self.active_session = Some(session);

        Ok(VirtualOutputId {
            adapter_luid: out.adapter_luid,
            target_id: out.target_id,
        })
    }

    fn preserve_display(&mut self) {
        if let Some(session) = self.active_session.take() {
            let previous = RETAINED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(session);
            drop(previous);
        }
    }
    fn remove_virtual_display(&mut self) {
        if let Some(session) = self.active_session.take() {
            drop(session);
        }
        if let Err(error) = query_display_config_snapshot(QDC_ONLY_ACTIVE_PATHS)
            .and_then(|active| snapshot::finish_live(&snapshot_path(), &active))
        {
            tracing::warn!(%error, "Display recovery snapshot retained");
        }
    }

    fn query_active_topology(&self) -> Result<DisplayTopologySnapshot, String> {
        query_display_config(QDC_ONLY_ACTIVE_PATHS, true)
    }

    fn query_all_paths(&self) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String> {
        Ok(query_display_config_snapshot(QDC_ALL_PATHS)?.paths)
    }

    fn apply_virtual_only(
        &self,
        target: VirtualOutputId,
        spec: VirtualDisplaySpec,
        all_paths: &[DISPLAYCONFIG_PATH_INFO],
    ) -> Result<(), String> {
        let (path_with_modes, modes) = build_virtual_only_config(target, spec, Some(all_paths))
            .ok_or_else(|| {
                format!(
                    "Виртуальный монитор (target_id={}) не найден в активных путях Windows",
                    target.target_id
                )
            })?;

        // ВАЖНО: никогда не передаём SDC_SAVE_TO_DATABASE, чтобы Windows не запоминала отключение физических экранов!
        let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        // SAFETY: Slices are valid for the synchronous SetDisplayConfig call.
        let status = unsafe { SetDisplayConfig(Some(&[path_with_modes]), Some(&modes), flags) };
        if status == 0 {
            return Ok(());
        }

        // Fallback: позволяем Windows автоматически подобрать зарегистрированный режим виртуального монитора
        tracing::warn!(
            status,
            "Retrying private display with Windows-selected timings"
        );
        let mut auto_path = path_with_modes;
        auto_path.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        auto_path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        // SAFETY: Single valid path, `modes` is None as modeInfoIdx is invalid.
        let fallback_status = unsafe { SetDisplayConfig(Some(&[auto_path]), None, flags) };
        if fallback_status == 0 {
            Ok(())
        } else {
            Err(format!(
                "SetDisplayConfig (virtual-only) вернул ошибку Win32: {status} / fallback: {fallback_status}"
            ))
        }
    }

    fn restore_topology(&self, snapshot: &DisplayTopologySnapshot) -> Result<(), String> {
        let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        // SAFETY: Both slices remain live during SetDisplayConfig. Saved mode
        // references are checked on load before restoring an on-disk snapshot.
        let status =
            unsafe { SetDisplayConfig(Some(&snapshot.paths), Some(&snapshot.modes), flags) };
        if status == 0 {
            return Ok(());
        }

        tracing::warn!(
            "Восстановление сохранённой топологии вернуло код {}, пробуем SDC_TOPOLOGY_EXTEND...",
            status
        );
        for topo_flag in [
            SDC_TOPOLOGY_EXTEND,
            SDC_TOPOLOGY_CLONE,
            SDC_TOPOLOGY_INTERNAL,
        ] {
            // SAFETY: Calling SetDisplayConfig with a system topology flag and None buffers.
            let fb =
                unsafe { SetDisplayConfig(None, None, SDC_APPLY | topo_flag | SDC_ALLOW_CHANGES) };
            tracing::warn!(
                topology = topo_flag.0,
                status = fb,
                "Display restore fallback"
            );
            if fb == 0 {
                return Ok(());
            }
        }
        Err(format!(
            "Не удалось восстановить физические мониторы (SetDisplayConfig={status})"
        ))
    }
}

pub struct VirtualDisplayManager<D: PrivacyDisplayDriver = SudoVdaDriver> {
    driver: D,
    mode: PrivacyDisplayMode,
    saved_topology: Option<DisplayTopologySnapshot>,
    active_target: Option<VirtualOutputId>,
}

impl<D: PrivacyDisplayDriver> VirtualDisplayManager<D> {
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            mode: PrivacyDisplayMode::Physical,
            saved_topology: None,
            active_target: None,
        }
    }

    pub fn mode(&self) -> PrivacyDisplayMode {
        self.mode
    }

    pub fn is_virtual_active(&self) -> bool {
        self.mode == PrivacyDisplayMode::VirtualActive
    }

    pub(crate) fn active_target(&self) -> Option<VirtualOutputId> {
        self.active_target
    }

    /// Включает приватный виртуальный дисплей и отключает физические мониторы.
    pub fn enable_privacy_display(
        &mut self,
        width: u32,
        height: u32,
        refresh_rate: u32,
    ) -> Result<VirtualDisplaySpec, String> {
        let spec = VirtualDisplaySpec::sanitized(width, height, refresh_rate);
        if self.mode == PrivacyDisplayMode::VirtualActive {
            // Если уже активен, сначала восстанавливаем, чтобы не потерять исходный снимок физических мониторов
            self.disable_privacy_display()?;
        }

        let snapshot = self.driver.query_active_topology()?;
        if snapshot.paths.is_empty() {
            return Err("Не найдено активных мониторов для сохранения топологии".to_string());
        }

        let target = match self.driver.create_virtual_display(spec) {
            Ok(target) => target,
            Err(e) => {
                self.driver.remove_virtual_display();
                return Err(e);
            }
        };

        let deadline = Instant::now() + TOPOLOGY_WAIT_TIMEOUT;
        let matching_paths = loop {
            match self.driver.query_all_paths() {
                Ok(paths) if find_virtual_path(&paths, target).is_some() => break paths,
                _ if Instant::now() < deadline && !ConsoleGuard::closing() => {
                    std::thread::sleep(TOPOLOGY_POLL_INTERVAL);
                }
                Ok(_) => {
                    self.driver.remove_virtual_display();
                    return Err(
                        "Таймаут ожидания появления виртуального монитора SudoVDA в Windows"
                            .to_string(),
                    );
                }
                Err(err) => {
                    self.driver.remove_virtual_display();
                    return Err(err);
                }
            }
        };

        if let Err(err) = self
            .driver
            .apply_virtual_only(target, spec, &matching_paths)
        {
            if let Err(restore_err) = self.driver.restore_topology(&snapshot) {
                tracing::error!(
                    "Ошибка аварийного отката топологии после сбоя virtual-only: {}",
                    restore_err
                );
                self.saved_topology = Some(snapshot);
                self.active_target = Some(target);
                self.mode = PrivacyDisplayMode::VirtualActive;
                return Err(format!("{err}: {restore_err}"));
            }
            self.driver.remove_virtual_display();
            return Err(err);
        }

        self.saved_topology = Some(snapshot);
        self.active_target = Some(target);
        self.mode = PrivacyDisplayMode::VirtualActive;
        Ok(spec)
    }

    /// Восстанавливает физические мониторы и удаляет виртуальный дисплей.
    pub fn disable_privacy_display(&mut self) -> Result<(), String> {
        if self.mode != PrivacyDisplayMode::VirtualActive {
            return Ok(());
        }
        let snapshot = self
            .saved_topology
            .as_ref()
            .ok_or("Missing physical display snapshot")?;
        self.driver.restore_topology(snapshot)?;
        self.driver.remove_virtual_display();
        self.active_target = None;
        self.mode = PrivacyDisplayMode::Physical;
        self.saved_topology = None;
        Ok(())
    }
}

impl Default for VirtualDisplayManager<SudoVdaDriver> {
    fn default() -> Self {
        Self::new(SudoVdaDriver::new())
    }
}

impl<D: PrivacyDisplayDriver> Drop for VirtualDisplayManager<D> {
    fn drop(&mut self) {
        if self.mode == PrivacyDisplayMode::VirtualActive {
            if let Err(err) = self.disable_privacy_display() {
                self.driver.preserve_display();
                tracing::error!(
                    "Ошибка восстановления физических мониторов при завершении VirtualDisplayManager: {}",
                    err
                );
            }
        }
    }
}

fn copy_ascii_field(dest: &mut [u8; 14], src: &[u8]) {
    let n = src.len().min(dest.len() - 1);
    dest[..n].copy_from_slice(&src[..n]);
    dest[n] = 0;
}

fn query_display_config_snapshot(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<DisplayTopologySnapshot, String> {
    query_display_config(flags, false)
}

// Query directly into zero-initialized, aligned backing storage. The on-disk
// format is versioned and local to the Windows DisplayConfig ABI.
static RETAINED: Mutex<Option<ActiveSudoVdaSession>> = Mutex::new(None);
fn snapshot_path() -> std::path::PathBuf {
    crate::HostConfig::config_path().with_file_name("physical-v1.bin")
}
#[derive(PartialEq, Eq)]
struct PhysicalOutput {
    id: u32,
    technology: windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY,
    rotation: windows::Win32::Devices::Display::DISPLAYCONFIG_ROTATION,
    refresh_rate: DISPLAYCONFIG_RATIONAL,
    source: DISPLAYCONFIG_SOURCE_MODE,
}

fn normalized_rate(mut rate: DISPLAYCONFIG_RATIONAL) -> DISPLAYCONFIG_RATIONAL {
    if rate.Denominator != 0 {
        let (mut a, mut b) = (rate.Numerator, rate.Denominator);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        rate.Numerator /= a;
        rate.Denominator /= a;
    }
    rate
}

fn physical_layout(
    snapshot: &DisplayTopologySnapshot,
    allow_indirect_wired: bool,
) -> Option<Vec<PhysicalOutput>> {
    use windows::Win32::Devices::Display::*;

    let mut outputs = Vec::with_capacity(snapshot.paths.len());
    for path in &snapshot.paths {
        let target = &path.targetInfo;
        if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0
            || !target.targetAvailable.as_bool()
            || !(allow_indirect_wired
                && target.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
                || matches!(
                    target.outputTechnology,
                    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                ))
        {
            return None;
        }
        let source = &path.sourceInfo;
        // SAFETY: Both snapshots use QDC_ONLY_ACTIVE_PATHS without virtual mode awareness.
        let index = unsafe { source.Anonymous.modeInfoIdx };
        let mode = snapshot.modes.get(index as usize)?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            || mode.id != source.id
            || mode.adapterId != source.adapterId
        {
            return None;
        }
        outputs.push(PhysicalOutput {
            id: target.id,
            technology: target.outputTechnology,
            rotation: target.rotation,
            refresh_rate: normalized_rate(target.refreshRate),
            // SAFETY: The mode type was checked above.
            source: unsafe { mode.Anonymous.sourceMode },
        });
    }
    (!outputs.is_empty()).then_some(outputs)
}

fn already_restored(saved: &DisplayTopologySnapshot, active: &DisplayTopologySnapshot) -> bool {
    let (Some(saved), Some(mut active)) =
        (physical_layout(saved, true), physical_layout(active, true))
    else {
        return false;
    };
    if saved.len() != active.len() {
        return false;
    }
    for output in saved {
        let Some(index) = active.iter().position(|candidate| candidate == &output) else {
            return false;
        };
        active.swap_remove(index);
    }
    true
}

pub fn recover_orphan() -> Result<(), String> {
    snapshot::recover(
        &snapshot_path(),
        || query_display_config_snapshot(QDC_ONLY_ACTIVE_PATHS),
        |saved| SudoVdaDriver::new().restore_topology(saved),
        remove_orphan,
    )
}

fn remove_orphan() -> Result<(), String> {
    let retained = RETAINED.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(active) = retained {
        drop(active);
    } else if let Ok(handle) = SudoVdaDriver::open_device() {
        SudoVdaDriver::verify_protocol(handle.0)?;
        let params = VirtualDisplayRemoveParams {
            monitor_guid: REMOTE_WARD_MONITOR_GUID,
        };
        ioctl_in_only(handle.0, IOCTL_REMOVE_VIRTUAL_DISPLAY, &params)?;
    }
    Ok(())
}
fn query_display_config(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
    save: bool,
) -> Result<DisplayTopologySnapshot, String> {
    for _ in 0..5 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: Valid mutable output pointers.
        let size_status =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if size_status.0 == 122 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if size_status.0 != 0 {
            return Err(format!(
                "GetDisplayConfigBufferSizes failed with Win32 code {}",
                size_status.0
            ));
        }

        if path_count > 256 || mode_count > 1024 {
            return Err("Topology too large".into());
        }
        let mut paths =
            vec![0u64; (path_count as usize * size_of::<DISPLAYCONFIG_PATH_INFO>()).div_ceil(8)];
        let mut modes =
            vec![0u64; (mode_count as usize * size_of::<DISPLAYCONFIG_MODE_INFO>()).div_ceil(8)];
        // SAFETY: Both zeroed, aligned arrays hold the requested counts, in elements.
        let query_status = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr().cast(),
                &mut mode_count,
                modes.as_mut_ptr().cast(),
                None,
            )
        };
        if query_status.0 == 122 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if query_status.0 != 0 {
            return Err(format!(
                "QueryDisplayConfig failed with Win32 code {}",
                query_status.0
            ));
        }
        let mut bytes = b"RWD1".to_vec();
        bytes.extend(path_count.to_le_bytes());
        bytes.extend(mode_count.to_le_bytes());
        bytes.extend_from_slice(
            &bytemuck::cast_slice::<u64, u8>(&paths)
                [..path_count as usize * size_of::<DISPLAYCONFIG_PATH_INFO>()],
        );
        bytes.extend_from_slice(
            &bytemuck::cast_slice::<u64, u8>(&modes)
                [..mode_count as usize * size_of::<DISPLAYCONFIG_MODE_INFO>()],
        );
        let mut snapshot = snapshot::decode(&bytes)?;
        if save {
            snapshot = snapshot::validate_saved(snapshot)?;
            snapshot::save(&snapshot_path(), bytes)
                .map_err(|e| format!("Cannot save physical topology: {e}"))?;
        }
        return Ok(snapshot);
    }
    Err("Display topology kept changing".into())
}

fn same_luid(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

fn find_virtual_path(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    target: VirtualOutputId,
) -> Option<&DISPLAYCONFIG_PATH_INFO> {
    paths
        .iter()
        .filter(|p| {
            same_luid(p.targetInfo.adapterId, target.adapter_luid)
                && p.targetInfo.id == target.target_id
                && p.targetInfo.targetAvailable.as_bool()
        })
        .min_by_key(|p| {
            let is_active = (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
            (!is_active, p.sourceInfo.id)
        })
}

fn build_virtual_only_config(
    target: VirtualOutputId,
    spec: VirtualDisplaySpec,
    all_paths: Option<&[DISPLAYCONFIG_PATH_INFO]>,
) -> Option<(DISPLAYCONFIG_PATH_INFO, [DISPLAYCONFIG_MODE_INFO; 2])> {
    let mut path = *find_virtual_path(all_paths?, target)?;
    path.flags = DISPLAYCONFIG_PATH_ACTIVE;
    path.sourceInfo.Anonymous.modeInfoIdx = 0;
    path.targetInfo.Anonymous.modeInfoIdx = 1;

    let source_mode = DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id: path.sourceInfo.id,
        adapterId: path.sourceInfo.adapterId,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                width: spec.width,
                height: spec.height,
                pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                position: POINTL { x: 0, y: 0 },
            },
        },
    };

    let hz = spec.refresh_rate;
    let target_mode = DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
        id: path.targetInfo.id,
        adapterId: path.targetInfo.adapterId,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            targetMode: DISPLAYCONFIG_TARGET_MODE {
                targetVideoSignalInfo: DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
                    pixelRate: u64::from(hz) * u64::from(spec.width) * u64::from(spec.height),
                    hSyncFreq: DISPLAYCONFIG_RATIONAL {
                        Numerator: hz.saturating_mul(spec.height),
                        Denominator: 1,
                    },
                    vSyncFreq: DISPLAYCONFIG_RATIONAL {
                        Numerator: hz,
                        Denominator: 1,
                    },
                    activeSize: windows::Win32::Devices::Display::DISPLAYCONFIG_2DREGION {
                        cx: spec.width,
                        cy: spec.height,
                    },
                    totalSize: windows::Win32::Devices::Display::DISPLAYCONFIG_2DREGION {
                        cx: spec.width,
                        cy: spec.height,
                    },
                    Anonymous:
                        windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_SIGNAL_INFO_0 {
                            videoStandard: 255,
                        },
                    scanLineOrdering: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
                },
            },
        },
    };

    Some((path, [source_mode, target_mode]))
}

fn ioctl_empty(handle: HANDLE, code: u32) -> Result<(), String> {
    let mut bytes_returned = 0u32;
    // SAFETY: Null buffers with length 0 for empty IOCTL control code.
    unsafe {
        DeviceIoControl(
            handle,
            code,
            None,
            0,
            None,
            0,
            Some(&mut bytes_returned),
            None,
        )
    }
    .map_err(|e| format!("DeviceIoControl(0x{code:08x}) failed: {e}"))
}

fn ioctl_in_only<T: Copy>(handle: HANDLE, code: u32, input: &T) -> Result<(), String> {
    let mut bytes_returned = 0u32;
    // SAFETY: `input` is valid and `size_of::<T>()` bytes long for the duration of the call.
    unsafe {
        DeviceIoControl(
            handle,
            code,
            Some(input as *const T as *const c_void),
            std::mem::size_of::<T>() as u32,
            None,
            0,
            Some(&mut bytes_returned),
            None,
        )
    }
    .map_err(|e| format!("DeviceIoControl(0x{code:08x}) failed: {e}"))
}

fn ioctl_out_only<O: Copy>(handle: HANDLE, code: u32, output: &mut O) -> Result<(), String> {
    let mut bytes_returned = 0u32;
    // SAFETY: `output` is mutable and `size_of::<O>()` bytes long for the duration of the call.
    unsafe {
        DeviceIoControl(
            handle,
            code,
            None,
            0,
            Some(output as *mut O as *mut c_void),
            std::mem::size_of::<O>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    }
    .map_err(|e| format!("DeviceIoControl(0x{code:08x}) failed: {e}"))?;
    check_ioctl_output::<O>(code, bytes_returned)
}

fn ioctl_in_out<I: Copy, O: Copy>(
    handle: HANDLE,
    code: u32,
    input: &I,
    output: &mut O,
) -> Result<u32, String> {
    let mut bytes_returned = 0u32;
    // SAFETY: Both `input` and `output` point to valid stack allocations for the duration of the call.
    unsafe {
        DeviceIoControl(
            handle,
            code,
            Some(input as *const I as *const c_void),
            std::mem::size_of::<I>() as u32,
            Some(output as *mut O as *mut c_void),
            std::mem::size_of::<O>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    }
    .map_err(|e| format!("DeviceIoControl(0x{code:08x}) failed: {e}"))?;
    Ok(bytes_returned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockState {
        created_specs: Mutex<Vec<VirtualDisplaySpec>>,
        removed_count: AtomicUsize,
        restored_count: AtomicUsize,
        preserved_count: AtomicUsize,
        applied_virtual_count: AtomicUsize,
        fail_restore: AtomicBool,
        fail_apply_virtual: AtomicBool,
        virtual_available_after_polls: AtomicUsize,
        fail_first_query: AtomicBool,
        poll_count: AtomicUsize,
    }

    impl Default for MockState {
        fn default() -> Self {
            Self {
                created_specs: Mutex::new(Vec::new()),
                removed_count: AtomicUsize::new(0),
                restored_count: AtomicUsize::new(0),
                preserved_count: AtomicUsize::new(0),
                applied_virtual_count: AtomicUsize::new(0),
                fail_restore: AtomicBool::new(false),
                fail_apply_virtual: AtomicBool::new(false),
                virtual_available_after_polls: AtomicUsize::new(1),
                fail_first_query: AtomicBool::new(false),
                poll_count: AtomicUsize::new(0),
            }
        }
    }

    struct MockDriver {
        state: Arc<MockState>,
    }

    impl MockDriver {
        fn target() -> VirtualOutputId {
            VirtualOutputId {
                adapter_luid: LUID {
                    LowPart: 0xABCD,
                    HighPart: 0,
                },
                target_id: 42,
            }
        }

        fn physical_path() -> DISPLAYCONFIG_PATH_INFO {
            let mut p = DISPLAYCONFIG_PATH_INFO {
                flags: DISPLAYCONFIG_PATH_ACTIVE,
                ..Default::default()
            };
            p.targetInfo.adapterId = LUID {
                LowPart: 0x1111,
                HighPart: 0,
            };
            p.targetInfo.id = 1;
            p.targetInfo.targetAvailable = true.into();
            p
        }

        fn virtual_path() -> DISPLAYCONFIG_PATH_INFO {
            let mut p = DISPLAYCONFIG_PATH_INFO::default();
            p.targetInfo.adapterId = Self::target().adapter_luid;
            p.targetInfo.id = Self::target().target_id;
            p.sourceInfo.id = 0;
            p.targetInfo.targetAvailable = true.into();
            p
        }
    }

    #[test]
    fn privacy_requires_one_active_matching_output() {
        let target = MockDriver::target();
        let mut path = MockDriver::virtual_path();
        assert!(!target.is_only_output(&[]));
        assert!(!target.is_only_output(&[path]));
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        assert!(target.is_only_output(&[path]));
        assert!(!target.is_only_output(&[MockDriver::physical_path()]));
        assert!(!target.is_only_output(&[path, MockDriver::physical_path()]));
        path.targetInfo.adapterId.LowPart ^= 1;
        assert!(!target.is_only_output(&[path]));
        path.targetInfo.adapterId = target.adapter_luid;
        path.targetInfo.id += 1;
        assert!(!target.is_only_output(&[path]));
    }

    impl PrivacyDisplayDriver for MockDriver {
        fn create_virtual_display(
            &mut self,
            spec: VirtualDisplaySpec,
        ) -> Result<VirtualOutputId, String> {
            self.state.created_specs.lock().unwrap().push(spec);
            Ok(Self::target())
        }

        fn remove_virtual_display(&mut self) {
            self.state.removed_count.fetch_add(1, Ordering::SeqCst);
        }

        fn preserve_display(&mut self) {
            self.state.preserved_count.fetch_add(1, Ordering::SeqCst);
        }

        fn query_active_topology(&self) -> Result<DisplayTopologySnapshot, String> {
            Ok(DisplayTopologySnapshot {
                paths: vec![Self::physical_path()],
                modes: Vec::new(),
            })
        }

        fn query_all_paths(&self) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String> {
            let n = self.state.poll_count.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 && self.state.fail_first_query.load(Ordering::SeqCst) {
                return Err("test transient error".into());
            }
            let mut paths = vec![Self::physical_path()];
            if n >= self
                .state
                .virtual_available_after_polls
                .load(Ordering::SeqCst)
            {
                paths.push(Self::virtual_path());
            }
            Ok(paths)
        }

        fn apply_virtual_only(
            &self,
            _target: VirtualOutputId,
            _spec: VirtualDisplaySpec,
            _all_paths: &[DISPLAYCONFIG_PATH_INFO],
        ) -> Result<(), String> {
            if self.state.fail_apply_virtual.load(Ordering::SeqCst) {
                return Err("mock apply failure".into());
            }
            self.state
                .applied_virtual_count
                .fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn restore_topology(&self, snapshot: &DisplayTopologySnapshot) -> Result<(), String> {
            if self.state.fail_restore.load(Ordering::Acquire) {
                return Err("restore failed".into());
            }
            assert_eq!(snapshot.paths.len(), 1);
            assert_eq!(snapshot.paths[0].targetInfo.id, 1);
            self.state.restored_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn recovery_after_reboot_checks_physical_layout_without_old_adapter_ids() {
        let (mut path, modes) = build_virtual_only_config(
            MockDriver::target(),
            VirtualDisplaySpec::sanitized(2560, 1440, 165),
            Some(&[MockDriver::virtual_path()]),
        )
        .unwrap();
        path.targetInfo.outputTechnology =
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL;
        let saved = DisplayTopologySnapshot {
            paths: vec![path],
            modes: modes.to_vec(),
        };
        let mut active = saved.clone();
        active.paths[0].targetInfo.adapterId.LowPart += 1;
        active.paths[0].sourceInfo.adapterId.LowPart += 1;
        for mode in &mut active.modes {
            mode.adapterId.LowPart += 1;
        }
        assert!(already_restored(&saved, &active));
        active.paths[0].targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: 60_000,
            Denominator: 1_000,
        };
        let mut at_sixty = saved.clone();
        at_sixty.paths[0].targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        assert!(already_restored(&at_sixty, &active));
        active.paths[0].targetInfo.refreshRate.Denominator = 1_001;
        assert!(!already_restored(&at_sixty, &active));
        active.paths[0].targetInfo.refreshRate = saved.paths[0].targetInfo.refreshRate;
        active.paths[0].targetInfo.refreshRate.Numerator += 1;
        assert!(!already_restored(&saved, &active));
        active.paths[0].targetInfo.refreshRate.Numerator -= 1;
        active.modes[0].Anonymous.sourceMode.position.x = 2560;
        assert!(!already_restored(&saved, &active));
        let mut virtual_only = saved.clone();
        virtual_only.paths[0].targetInfo.outputTechnology =
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        assert!(!already_restored(&virtual_only, &virtual_only));
    }

    #[test]
    fn device_path_cannot_use_padding_or_missing_terminator() {
        let words = [8u32, 0x0042_0041, 0x0000_0043];
        assert_eq!(device_path(&words, 12), Some(&[65, 66, 67, 0][..]));
        for bytes in [0, 3, 4, 6, 10, 11, 14, usize::MAX] {
            assert_eq!(device_path(&words, bytes), None);
        }
        assert_eq!(device_path(&[8, 0], 8), None);
        assert_eq!(device_path(&[8, 65], 8), Some(&[65, 0][..]));
    }

    #[test]
    fn driver_output_must_match_the_fixed_abi() {
        for bytes in [0, 1, 3, 5, u32::MAX] {
            assert!(check_ioctl_output::<VirtualDisplayGetProtocolVersionOut>(
                IOCTL_GET_PROTOCOL_VERSION,
                bytes
            )
            .is_err());
        }
        for bytes in [0, 8, 11, 13] {
            assert!(
                check_ioctl_output::<VirtualDisplayAddOut>(IOCTL_ADD_VIRTUAL_DISPLAY, bytes)
                    .is_err()
            );
        }
        check_ioctl_output::<VirtualDisplayGetProtocolVersionOut>(IOCTL_GET_PROTOCOL_VERSION, 4)
            .unwrap();
        check_ioctl_output::<VirtualDisplayAddOut>(IOCTL_ADD_VIRTUAL_DISPLAY, 12).unwrap();
    }

    #[test]
    fn sudovda_ioctl_abi_matches_c_headers() {
        assert_eq!(IOCTL_ADD_VIRTUAL_DISPLAY, 0x0022_2000);
        assert_eq!(IOCTL_REMOVE_VIRTUAL_DISPLAY, 0x0022_2004);
        assert_eq!(IOCTL_SET_RENDER_ADAPTER, 0x0022_2008);
        assert_eq!(IOCTL_DRIVER_PING, 0x0022_2220);
        assert_eq!(IOCTL_GET_PROTOCOL_VERSION, 0x0022_23FC);
        assert_eq!(std::mem::size_of::<VirtualDisplayAddParams>(), 56);
        assert_eq!(std::mem::size_of::<VirtualDisplayAddOut>(), 12);
        assert_eq!(std::mem::size_of::<VirtualDisplayRemoveParams>(), 16);
        assert_eq!(
            std::mem::size_of::<VirtualDisplaySetRenderAdapterParams>(),
            8
        );
        assert_eq!(
            std::mem::size_of::<VirtualDisplayGetProtocolVersionOut>(),
            4
        );
    }

    #[test]
    fn build_virtual_only_config_selects_virtual_target_at_origin() {
        let target = MockDriver::target();
        let paths = vec![MockDriver::physical_path(), MockDriver::virtual_path()];
        let spec = VirtualDisplaySpec::sanitized(2561, 1601, 0);
        assert_eq!(
            spec,
            VirtualDisplaySpec {
                width: 2560,
                height: 1600,
                refresh_rate: 60,
            }
        );

        let (path, modes) = build_virtual_only_config(target, spec, Some(&paths)).unwrap();
        assert_eq!(path.targetInfo.id, target.target_id);
        assert_eq!(
            path.flags & DISPLAYCONFIG_PATH_ACTIVE,
            DISPLAYCONFIG_PATH_ACTIVE
        );

        // SAFETY: Reading initialized union variants according to `infoType` and active `modeInfoIdx`.
        unsafe {
            assert_eq!(path.sourceInfo.Anonymous.modeInfoIdx, 0);
            assert_eq!(path.targetInfo.Anonymous.modeInfoIdx, 1);
            assert_eq!(modes[0].infoType, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
            assert_eq!(modes[0].Anonymous.sourceMode.width, 2560);
            assert_eq!(modes[0].Anonymous.sourceMode.height, 1600);
            assert_eq!(modes[0].Anonymous.sourceMode.position.x, 0);
            assert_eq!(modes[0].Anonymous.sourceMode.position.y, 0);
            assert_eq!(modes[1].infoType, DISPLAYCONFIG_MODE_INFO_TYPE_TARGET);
            assert_eq!(
                modes[1]
                    .Anonymous
                    .targetMode
                    .targetVideoSignalInfo
                    .vSyncFreq
                    .Numerator,
                60
            );
        }
    }

    #[test]
    fn transient_enumeration_error_is_retried_before_rollback() {
        let state = Arc::new(MockState::default());
        state.fail_first_query.store(true, Ordering::Release);
        let mut manager = VirtualDisplayManager::new(MockDriver {
            state: state.clone(),
        });
        manager.enable_privacy_display(1920, 1080, 60).unwrap();
        assert_eq!(state.poll_count.load(Ordering::Acquire), 2);
        assert_eq!(state.removed_count.load(Ordering::Acquire), 0);
        manager.disable_privacy_display().unwrap();
    }

    #[test]
    fn keepalive_retries_and_stop_can_be_set_during_ping() {
        let signal = (Mutex::new(false), Condvar::new());
        let mut attempts = 0;
        keepalive(&signal, Duration::from_millis(1), || {
            attempts += 1;
            if attempts == 1 {
                return Err("temporary".into());
            }
            *signal.0.try_lock().expect("stop was locked during ping") = true;
            Ok(())
        });
        assert_eq!(attempts, 2);
        keepalive(&signal, KEEPALIVE_INTERVAL, || unreachable!());
    }

    #[test]
    fn privacy_display_lifecycle_enable_disable_and_drop_restore() {
        let state = Arc::new(MockState::default());
        {
            let mut mgr = VirtualDisplayManager::new(MockDriver {
                state: Arc::clone(&state),
            });
            assert_eq!(mgr.mode(), PrivacyDisplayMode::Physical);

            let spec = mgr.enable_privacy_display(2560, 1600, 120).unwrap();
            assert_eq!(spec.width, 2560);
            assert_eq!(mgr.mode(), PrivacyDisplayMode::VirtualActive);
            assert_eq!(state.applied_virtual_count.load(Ordering::SeqCst), 1);

            mgr.disable_privacy_display().unwrap();
            assert_eq!(mgr.mode(), PrivacyDisplayMode::Physical);
            assert_eq!(state.restored_count.load(Ordering::SeqCst), 1);
            assert_eq!(state.removed_count.load(Ordering::SeqCst), 1);

            // Re-enable and rely on Drop to restore physical displays automatically
            mgr.enable_privacy_display(1920, 1080, 144).unwrap();
            assert_eq!(mgr.mode(), PrivacyDisplayMode::VirtualActive);
        }
        assert_eq!(state.restored_count.load(Ordering::SeqCst), 2);
        assert_eq!(state.removed_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_restore_retains_virtual_and_snapshot_for_retry() {
        let state = Arc::new(MockState::default());
        let mut mgr = VirtualDisplayManager::new(MockDriver {
            state: state.clone(),
        });
        mgr.enable_privacy_display(1920, 1080, 60).unwrap();
        state.fail_restore.store(true, Ordering::Release);
        assert!(mgr.disable_privacy_display().is_err());
        assert!(mgr.is_virtual_active());
        assert_eq!(state.removed_count.load(Ordering::Acquire), 0);
        let server = crate::RemoteWardHost::new(crate::HostConfig::default()).state();
        let mut retry = crate::server::supervisor::RestoreRetry::default();
        let now = std::time::Instant::now();
        retry.publish(&server, now, mgr.is_virtual_active(), true);
        assert!(server.privacy_display_enabled.load(Ordering::Acquire));
        assert!(server.restore_failed.load(Ordering::Acquire));
        assert!(!retry.due(now, 0, true));
        let next = now + std::time::Duration::from_secs(1);
        assert!(!retry.due(next, 77, true));
        assert!(retry.due(next, 0, true));
        retry.publish(&server, next, true, true);
        assert!(!retry.due(next + std::time::Duration::from_secs(1), 0, true));
        state.fail_restore.store(false, Ordering::Release);
        mgr.disable_privacy_display().unwrap();
        retry.publish(&server, next, mgr.is_virtual_active(), false);
        assert!(!server.privacy_display_enabled.load(Ordering::Acquire));
        assert!(!server.restore_failed.load(Ordering::Acquire));
        assert_eq!(state.removed_count.load(Ordering::Acquire), 1);
    }
    #[test]
    fn failed_switch_and_rollback_prevent_replacement_until_restore() {
        let state = Arc::new(MockState::default());
        let mut mgr = VirtualDisplayManager::new(MockDriver {
            state: state.clone(),
        });
        state.fail_apply_virtual.store(true, Ordering::Release);
        state.fail_restore.store(true, Ordering::Release);
        assert!(mgr.enable_privacy_display(1920, 1080, 60).is_err());
        assert!(mgr.is_virtual_active());
        assert!(mgr.enable_privacy_display(1280, 720, 60).is_err());
        assert_eq!(state.created_specs.lock().unwrap().len(), 1);
        assert_eq!(state.removed_count.load(Ordering::Acquire), 0);
        state.fail_apply_virtual.store(false, Ordering::Release);
        state.fail_restore.store(false, Ordering::Release);
        for _ in 0..100 {
            mgr.enable_privacy_display(1280, 720, 60).unwrap();
            mgr.disable_privacy_display().unwrap();
            assert!(!mgr.is_virtual_active());
        }
        assert_eq!(state.restored_count.load(Ordering::Acquire), 101);
        assert_eq!(state.removed_count.load(Ordering::Acquire), 101);
        mgr.enable_privacy_display(1920, 1080, 60).unwrap();
        state.fail_restore.store(true, Ordering::Release);
        drop(mgr);
        assert_eq!(state.preserved_count.load(Ordering::Acquire), 1);
        assert_eq!(state.removed_count.load(Ordering::Acquire), 101);
    }

    #[test]
    fn privacy_display_rolls_back_if_apply_fails() {
        let state = Arc::new(MockState::default());
        state.fail_apply_virtual.store(true, Ordering::SeqCst);
        let mut mgr = VirtualDisplayManager::new(MockDriver {
            state: Arc::clone(&state),
        });
        let err = mgr.enable_privacy_display(1920, 1080, 60).unwrap_err();
        assert!(err.contains("mock apply failure"));
        assert_eq!(mgr.mode(), PrivacyDisplayMode::Physical);
        assert_eq!(state.restored_count.load(Ordering::SeqCst), 1);
        assert_eq!(state.removed_count.load(Ordering::SeqCst), 1);
    }
}
