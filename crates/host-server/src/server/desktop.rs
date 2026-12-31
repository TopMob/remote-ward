use super::*;
use windows::Win32::{
    Foundation::{BOOL, HWND, LPARAM},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
    UI::WindowsAndMessaging::*,
};

struct Window {
    handle: usize,
    pid: u32,
    thread: u32,
    maximized: bool,
}

impl Window {
    fn alive_visible(&self) -> bool {
        let hwnd = HWND(self.handle as _);
        let mut pid = 0;
        // SAFETY: Revalidate the borrowed handle before using it after a disconnect.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid)) == self.thread
                && pid == self.pid
                && IsWindowVisible(hwnd).as_bool()
        }
    }

    fn minimized(&self) -> Option<HWND> {
        let hwnd = HWND(self.handle as _);
        // SAFETY: Revalidate the borrowed handle and confirm it is still iconic.
        (self.alive_visible() && unsafe { IsIconic(hwnd).as_bool() }).then_some(hwnd)
    }
}

unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
    let mut cloaked = 0u32;
    // SAFETY: EnumWindows calls synchronously with the exclusive Vec pointer from minimize.
    unsafe {
        if hwnd != GetShellWindow()
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_MINIMIZEBOX.0 != 0
            && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
            && GetWindow(hwnd, GW_OWNER).is_err()
            && DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4).is_ok()
            && cloaked == 0
        {
            let mut pid = 0;
            let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if thread != 0 {
                (*(data.0 as *mut Vec<Window>)).push(Window {
                    handle: hwnd.0 as usize,
                    pid,
                    thread,
                    maximized: IsZoomed(hwnd).as_bool(),
                });
            }
        }
    }
    BOOL(1)
}

fn minimize() -> Vec<Window> {
    let mut windows: Vec<Window> = Vec::new();
    // SAFETY: The vector lives through enumeration. ShowWindowAsync queues work on each owner thread.
    unsafe {
        if let Err(err) = EnumWindows(Some(collect), LPARAM(&raw mut windows as isize)) {
            tracing::warn!(%err, "window enumeration failed");
            return Vec::new();
        }
        windows.retain(|w| ShowWindowAsync(HWND(w.handle as _), SW_SHOWMINNOACTIVE).as_bool());
    }
    let deadline = Instant::now() + Duration::from_millis(350);
    while Instant::now() < deadline && windows.iter().any(|w| w.minimized().is_none()) {
        std::thread::sleep(Duration::from_millis(10));
    }
    windows.retain(Window::alive_visible);
    windows
}

#[derive(Default)]
pub(super) struct Desktop {
    display: Option<PrivacyDisplayRequest>,
    hidden: Option<Vec<Window>>,
    resume_attempt: u64,
}

impl Desktop {
    pub(super) fn matches_display(&self, req: PrivacyDisplayRequest) -> bool {
        let mode = |r: PrivacyDisplayRequest| {
            crate::virtual_display::VirtualDisplaySpec::sanitized(r.width, r.height, r.refresh_rate)
        };
        req.enabled && self.display.is_some_and(|active| mode(active) == mode(req))
    }

    pub(super) fn switched(&mut self, req: PrivacyDisplayRequest) {
        self.display = req.enabled.then_some(req);
    }

    pub(super) async fn hide(&mut self, state: Arc<ServerState>) {
        if self.display.is_none() || self.hidden.is_some() {
            return;
        }
        match tokio::task::spawn_blocking(move || {
            (state.session_id.load(Ordering::Acquire) == 0).then(minimize)
        })
        .await
        {
            Ok(windows) => self.hidden = windows,
            Err(err) => tracing::warn!(%err, "desktop minimize failed"),
        }
    }

    pub(super) fn reconnect(&mut self, sid: u64) -> Option<PrivacyDisplayRequest> {
        self.hidden.as_ref()?;
        if sid == 0 || self.resume_attempt == sid {
            return None;
        }
        self.resume_attempt = sid;
        Some(PrivacyDisplayRequest {
            session_id: sid,
            ..self.display?
        })
    }

    pub(super) async fn restore(&mut self, state: Arc<ServerState>, sid: u64) {
        let require_session = self.display.is_some();
        let Some(windows) = self.hidden.take() else {
            return;
        };
        match tokio::task::spawn_blocking(move || {
            let _guard = state.session_lifecycle_lock.lock();
            if require_session && state.session_id.load(Ordering::Acquire) != sid {
                return Some(windows);
            }
            for w in windows.iter().rev() {
                if let Some(hwnd) = w.minimized() {
                    let mode = if w.maximized {
                        SW_SHOWMAXIMIZED
                    } else {
                        SW_SHOWNOACTIVATE
                    };
                    // SAFETY: Only post to windows still minimized and owned by the original thread.
                    unsafe {
                        let _ = ShowWindowAsync(hwnd, mode);
                    }
                }
            }
            None
        })
        .await
        {
            Ok(remaining) => self.hidden = remaining,
            Err(err) => tracing::warn!(%err, "desktop restore failed"),
        }
    }
}

#[tokio::test]
async fn reconnect_requires_hidden_windows_and_resumes_once_per_session() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let mut desktop = Desktop::default();
    let req = PrivacyDisplayRequest {
        session_id: 1,
        enabled: true,
        width: 1920,
        height: 1080,
        refresh_rate: 60,
    };
    desktop.switched(req);
    assert!(desktop.matches_display(PrivacyDisplayRequest {
        session_id: 2,
        ..req
    }));
    assert!(!desktop.matches_display(PrivacyDisplayRequest {
        enabled: false,
        ..req
    }));
    assert!(!desktop.matches_display(PrivacyDisplayRequest {
        refresh_rate: 120,
        ..req
    }));
    assert!(!desktop.matches_display(PrivacyDisplayRequest { width: 1280, ..req }));
    assert!(desktop.reconnect(2).is_none());
    desktop.hidden = Some(Vec::new());
    assert!(desktop.reconnect(0).is_none());
    let resume = desktop.reconnect(2).unwrap();
    assert_eq!(
        (
            resume.session_id,
            resume.width,
            resume.height,
            resume.refresh_rate
        ),
        (2, 1920, 1080, 60)
    );
    assert!(desktop.reconnect(2).is_none());
    state.session_id.store(3, Ordering::Release);
    desktop.restore(state.clone(), 2).await;
    assert!(desktop.reconnect(3).is_some());
    desktop.restore(state, 3).await;
    assert!(desktop.reconnect(4).is_none());
    desktop.hidden = Some(Vec::new());
    desktop.switched(PrivacyDisplayRequest {
        enabled: false,
        ..req
    });
    assert!(desktop.reconnect(5).is_none());
}

#[tokio::test]
async fn disabling_privacy_display_retains_hidden_windows_until_restored() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let mut desktop = Desktop::default();
    let req = PrivacyDisplayRequest {
        session_id: 7,
        enabled: true,
        width: 1920,
        height: 1080,
        refresh_rate: 60,
    };
    desktop.switched(req);
    desktop.hidden = Some(Vec::new());
    desktop.switched(PrivacyDisplayRequest {
        enabled: false,
        ..req
    });
    assert!(desktop.hidden.is_some());
    assert!(desktop.reconnect(8).is_none());
    desktop.restore(state, 999).await;
    assert!(desktop.hidden.is_none());
}
