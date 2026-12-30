use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, HANDLE, HINSTANCE,
    HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconGetRect,
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NINF_KEY, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER,
    NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu,
    CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, FindWindowW, GetCursorPos,
    GetWindowThreadProcessId, LoadIconW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, TrackPopupMenu, HICON, IDI_APPLICATION, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSGFLT_ALLOW, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use winit::event_loop::EventLoopProxy;

#[cfg(debug_assertions)]
pub const WINDOW_CLASS: &str = "RemoteWard.Launcher.Window.Debug.v1";
#[cfg(debug_assertions)]
const MENU_WINDOW_CLASS: PCWSTR = w!("RemoteWard.TrayMenu.Debug.v1");
#[cfg(debug_assertions)]
const MUTEX_NAME: PCWSTR = w!("Local\\RemoteWard.Launcher.Instance.Debug.v1");
#[cfg(not(debug_assertions))]
pub const WINDOW_CLASS: &str = "RemoteWard.Launcher.Window.v1";
#[cfg(not(debug_assertions))]
const MENU_WINDOW_CLASS: PCWSTR = w!("RemoteWard.TrayMenu.v1");
#[cfg(not(debug_assertions))]
const MUTEX_NAME: PCWSTR = w!("Local\\RemoteWard.Launcher.Instance.v1");
const ACTIVATION_MESSAGE: PCWSTR = w!("RemoteWard.Launcher.Activate.v1");
const CALLBACK: u32 = WM_APP + 0x33;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const TRAY_ID: u32 = 1;
const SUBCLASS_ID: usize = 0x524D57;

fn instance_sddl(user_sid: &str) -> Vec<u16> {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)")
        .encode_utf16()
        .chain([0])
        .collect()
}

pub struct Instance(HANDLE);

impl Instance {
    pub fn acquire(activate: bool) -> windows::core::Result<Option<Self>> {
        use windows::Win32::{
            Foundation::{LocalFree, HLOCAL},
            Security::{Authorization::*, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES},
        };
        let user_sid = crate::elevation::current_user_sid()?;
        let sddl = instance_sddl(&user_sid);
        let (handle, duplicate) = {
            // SAFETY: `sddl` is a null-terminated UTF-16 string; `sd` is released via `LocalFree`
            // immediately after `CreateMutexW` consumes it.
            unsafe {
                let mut sd = PSECURITY_DESCRIPTOR::default();
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )?;
                let attrs = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };
                let result = CreateMutexW(Some(&attrs), false, MUTEX_NAME);
                let duplicate = GetLastError() == ERROR_ALREADY_EXISTS;
                let _ = LocalFree(HLOCAL(sd.0));
                (result?, duplicate)
            }
        };
        let guard = Self(handle);
        if !duplicate {
            return Ok(Some(guard));
        }
        if activate {
            let class: Vec<_> = WINDOW_CLASS.encode_utf16().chain([0]).collect();
            // SAFETY: `class` is null-terminated UTF-16; foreground permission is granted only
            // to the owning PID of the matched launcher window.
            unsafe {
                if let Ok(window) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) {
                    let mut pid = 0u32;
                    let _ = GetWindowThreadProcessId(window, Some(&mut pid));
                    if pid != 0 {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                    let msg = RegisterWindowMessageW(ACTIVATION_MESSAGE);
                    if msg != 0 {
                        let _ = PostMessageW(window, msg, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        Ok(None)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: `Instance` uniquely owns the mutex handle returned by `CreateMutexW`.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    Wake,
    Open,
    Menu,
    Action(MenuAction),
    ExplorerRestarted,
    HostChanged,
    Service(remote_ward_service::ServiceStatus),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuAction {
    Open,
    ToggleHost,
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    Service,
    Off,
    Starting,
    Ready,
    Connected,
    Stopping,
    Error,
}

impl HostStatus {
    fn can_toggle(self) -> bool {
        !matches!(self, Self::Stopping | Self::Service)
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Service => "Remote-Ward · хостом управляет служба Windows",
            Self::Off => "Remote-Ward · хост выключен",
            Self::Starting => "Remote-Ward · запуск хоста",
            Self::Ready => "Remote-Ward · хост ждёт подключения",
            Self::Connected => "Remote-Ward · клиент подключён",
            Self::Stopping => "Remote-Ward · остановка хоста",
            Self::Error => "Remote-Ward · ошибка запуска хоста",
        }
    }

    fn menu_label(self) -> &'static str {
        match self {
            Self::Service => "Хостом управляет служба",
            Self::Off | Self::Error => "Запустить хост",
            Self::Starting | Self::Ready | Self::Connected => "Остановить хост",
            Self::Stopping => "Остановка хоста…",
        }
    }
}

struct Callback {
    proxy: EventLoopProxy<Event>,
    taskbar_created: u32,
    activate: u32,
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    context: usize,
) -> LRESULT {
    // SAFETY: `context` points to the heap-allocated `Callback` owned by `Tray`, which removes
    // this subclass in `Drop` before freeing `_callback`.
    let ctx = unsafe { &*(context as *const Callback) };
    if msg == ctx.taskbar_created {
        let _ = ctx.proxy.send_event(Event::ExplorerRestarted);
        // SAFETY: forward `TaskbarCreated` so downstream handlers observe shell restarts.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let event = if msg == CALLBACK {
        match (lparam.0 as u32) & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP => Some(Event::Open),
            WM_CONTEXTMENU => Some(Event::Menu),
            _ => None,
        }
    } else if msg == ctx.activate {
        Some(Event::Open)
    } else {
        // SAFETY: standard subclass chaining for unhandled messages.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    };
    if let Some(event) = event {
        let _ = ctx.proxy.send_event(event);
    }
    LRESULT(0)
}

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    ready: bool,
    state: HostStatus,
    proxy: EventLoopProxy<Event>,
    menu_open: Arc<AtomicBool>,
    _callback: Box<Callback>,
}

impl Tray {
    pub fn new(hwnd: HWND, proxy: EventLoopProxy<Event>) -> windows::core::Result<Self> {
        // SAFETY: `hwnd` is a valid launcher window on the UI thread; `_callback` stays boxed
        // at a stable address until `RemoveWindowSubclass` runs in `Tray::drop`.
        unsafe {
            let icon = GetModuleHandleW(PCWSTR::null())
                .and_then(|module| LoadIconW(module, PCWSTR(std::ptr::without_provenance(1))))
                .or_else(|_| LoadIconW(None, IDI_APPLICATION))?;
            let context = Box::new(Callback {
                proxy: proxy.clone(),
                taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
                activate: RegisterWindowMessageW(ACTIVATION_MESSAGE),
            });
            if context.taskbar_created == 0 || context.activate == 0 {
                return Err(windows::core::Error::from_win32());
            }
            ChangeWindowMessageFilterEx(hwnd, context.activate, MSGFLT_ALLOW, None)?;
            ChangeWindowMessageFilterEx(hwnd, context.taskbar_created, MSGFLT_ALLOW, None)?;
            ChangeWindowMessageFilterEx(hwnd, CALLBACK, MSGFLT_ALLOW, None)?;
            SetWindowSubclass(
                hwnd,
                Some(subclass),
                SUBCLASS_ID,
                &*context as *const Callback as usize,
            )
            .ok()?;
            Ok(Self {
                hwnd,
                icon,
                ready: false,
                state: HostStatus::Off,
                proxy,
                menu_open: Arc::new(AtomicBool::new(false)),
                _callback: context,
            })
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: CALLBACK,
            hIcon: self.icon,
            ..Default::default()
        };
        for (dst, src) in data
            .szTip
            .iter_mut()
            .zip(self.state.tooltip().encode_utf16())
        {
            *dst = src;
        }
        data
    }

    pub fn ensure_registered(&mut self) -> bool {
        // SAFETY: `self.data()` builds a valid `NOTIFYICONDATAW` with matching `cbSize`.
        if self.ready && unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data()).as_bool() } {
            return true;
        }
        self.register()
    }

    pub fn register(&mut self) -> bool {
        let mut data = self.data();
        // SAFETY: `data` has initialized `cbSize`, valid `hwnd` and icon handle.
        self.ready = unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            Shell_NotifyIconW(NIM_ADD, &data).as_bool()
        };
        if self.ready {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            // SAFETY: `data` matches the just-registered tray icon identifier.
            if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data).as_bool() } {
                tracing::warn!("Не удалось установить версию уведомлений значка в трее");
            }
        }
        self.ready
    }

    pub fn set_status(&mut self, status: HostStatus) {
        if self.state != status {
            self.state = status;
            if self.ready {
                let data = self.data();
                // SAFETY: `data` has matching `cbSize` and targets this window's tray icon.
                if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() } {
                    tracing::warn!("Не удалось обновить статус значка в трее");
                    self.ready = false;
                }
            }
        }
    }

    pub fn open_menu(&self) -> windows::core::Result<bool> {
        if self.menu_open.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut position = POINT::default();
        let own_icon = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        };
        // SAFETY: `own_icon` and `position` are initialized stack structs queried on the owning UI thread.
        unsafe {
            if let Ok(rect) = Shell_NotifyIconGetRect(&own_icon) {
                position.x = (rect.left + rect.right) / 2;
                position.y = rect.top;
            } else {
                GetCursorPos(&mut position)?;
            }
        }
        let state = self.state;
        let proxy = self.proxy.clone();
        spawn_menu_guarded(&self.menu_open, move || {
            match run_popup_menu(state, position) {
                Ok(action) => {
                    route_menu_action(action, |event| {
                        let _ = proxy.send_event(event);
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "tray menu worker failed");
                }
            }
        })
        .map_err(|error| {
            windows::core::Error::new(windows::Win32::Foundation::E_FAIL, error.to_string())
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: removes the icon and subclass before `_callback` is freed.
        unsafe {
            if self.ready {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            }
            let _ = RemoveWindowSubclass(self.hwnd, Some(subclass), SUBCLASS_ID);
        }
    }
}

struct MenuOpenGuard(Arc<AtomicBool>);

impl MenuOpenGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(flag)))
    }
}

impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn spawn_menu_guarded(
    flag: &Arc<AtomicBool>,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<bool> {
    let Some(guard) = MenuOpenGuard::try_acquire(flag) else {
        return Ok(false);
    };
    std::thread::Builder::new()
        .name("tray-menu".into())
        .spawn(move || {
            let _guard = guard;
            run();
        })?;
    Ok(true)
}

fn menu_action_from_cmd(cmd: i32, state: HostStatus) -> Option<MenuAction> {
    match cmd {
        1 => Some(MenuAction::Open),
        2 if state.can_toggle() => Some(MenuAction::ToggleHost),
        3 => Some(MenuAction::Exit),
        _ => None,
    }
}

fn route_menu_action(action: Option<MenuAction>, send: impl FnOnce(Event)) -> Option<Event> {
    let event = Event::Action(action?);
    send(event);
    Some(event)
}

unsafe extern "system" fn menu_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Forwards all messages for the temporary popup owner window to Win32 default handling.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct TempWindow(HWND);

impl TempWindow {
    fn create(position: POINT) -> windows::core::Result<Self> {
        // SAFETY: Registers a lightweight popup class using `menu_wnd_proc` and creates a hidden
        // top-level tool window owned by the calling worker thread.
        unsafe {
            let module = GetModuleHandleW(PCWSTR::null())?;
            let instance = HINSTANCE(module.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(menu_wnd_proc),
                hInstance: instance,
                lpszClassName: MENU_WINDOW_CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(windows::core::Error::from_win32());
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                MENU_WINDOW_CLASS,
                w!(""),
                WS_POPUP,
                position.x,
                position.y,
                0,
                0,
                None,
                None,
                instance,
                None,
            )?;
            Ok(Self(hwnd))
        }
    }
}

impl Drop for TempWindow {
    fn drop(&mut self) {
        // SAFETY: `TempWindow` uniquely owns the temporary HWND created on this thread.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn run_popup_menu(state: HostStatus, position: POINT) -> windows::core::Result<Option<MenuAction>> {
    let owner = TempWindow::create(position)?;
    let menu = Popup::new()?;
    menu.append(1, "Открыть Remote-Ward", true)?;
    menu.append(2, state.menu_label(), state.can_toggle())?;
    // SAFETY: `menu.0` is a valid HMENU owned by `Popup`.
    unsafe {
        AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null())?;
    }
    menu.append(3, "Выход", true)?;
    // SAFETY: `owner.0` is a valid top-level window created on this thread and `menu.0` stays
    // alive until `Popup::drop` after `TrackPopupMenu` returns.
    unsafe {
        let _ = SetForegroundWindow(owner.0);
        let result = TrackPopupMenu(
            menu.0,
            TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            position.x,
            position.y,
            0,
            owner.0,
            None,
        );
        let _ = PostMessageW(owner.0, WM_NULL, WPARAM(0), LPARAM(0));
        Ok(menu_action_from_cmd(result.0, state))
    }
}

struct Popup(windows::Win32::UI::WindowsAndMessaging::HMENU);

impl Popup {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: `CreatePopupMenu` returns an owned HMENU wrapped immediately in `Popup`.
        unsafe { CreatePopupMenu().map(Self) }
    }

    fn append(&self, id: usize, title: &str, enabled: bool) -> windows::core::Result<()> {
        let title: Vec<_> = title.encode_utf16().chain([0]).collect();
        let mut flags = MF_STRING;
        if !enabled {
            flags |= MF_GRAYED;
        }
        // SAFETY: `self.0` is a valid HMENU and `title` is null-terminated UTF-16 for this call.
        unsafe { AppendMenuW(self.0, flags, id, PCWSTR(title.as_ptr())) }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        // SAFETY: `Popup` uniquely owns the HMENU created by `CreatePopupMenu`.
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::PSECURITY_DESCRIPTOR;

    #[test]
    fn service_ownership_disables_host_toggle_only_while_needed() {
        assert!(!HostStatus::Service.can_toggle());
        assert!(!HostStatus::Stopping.can_toggle());
        assert!(HostStatus::Off.can_toggle());
        assert!(HostStatus::Connected.can_toggle());
    }

    #[test]
    fn menu_open_guard_prevents_duplicates_and_releases_after_worker_exit() {
        let menu_open = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        assert!(spawn_menu_guarded(&menu_open, move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        })
        .unwrap());
        entered_rx.recv().unwrap();

        assert!(!spawn_menu_guarded(&menu_open, || {
            panic!("duplicate menu worker must not spawn");
        })
        .unwrap());

        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while menu_open.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "menu_open stayed set");
            std::thread::yield_now();
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        assert!(spawn_menu_guarded(&menu_open, move || {
            let _ = done_tx.send(());
        })
        .unwrap());
        done_rx.recv().unwrap();
    }

    #[test]
    fn menu_command_mapping_and_event_routing() {
        assert_eq!(
            menu_action_from_cmd(1, HostStatus::Off),
            Some(MenuAction::Open)
        );
        assert_eq!(
            menu_action_from_cmd(2, HostStatus::Off),
            Some(MenuAction::ToggleHost)
        );
        assert_eq!(menu_action_from_cmd(2, HostStatus::Service), None);
        assert_eq!(menu_action_from_cmd(2, HostStatus::Stopping), None);
        assert_eq!(
            menu_action_from_cmd(3, HostStatus::Ready),
            Some(MenuAction::Exit)
        );
        assert_eq!(menu_action_from_cmd(0, HostStatus::Off), None);

        let mut sent = Vec::new();
        assert_eq!(route_menu_action(None, |ev| sent.push(ev)), None);
        assert!(sent.is_empty());
        assert_eq!(
            route_menu_action(Some(MenuAction::ToggleHost), |ev| sent.push(ev)),
            Some(Event::Action(MenuAction::ToggleHost))
        );
        assert_eq!(sent, [Event::Action(MenuAction::ToggleHost)]);
    }

    #[test]
    fn instance_mutex_sddl_is_valid_for_current_user() {
        let sid = crate::elevation::current_user_sid().unwrap();
        let sddl = instance_sddl(&sid);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is null-terminated UTF-16; `sd` is freed immediately via `LocalFree`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .expect("SDDL must parse");
            let _ = LocalFree(HLOCAL(sd.0));
        }
    }
}
