use crate::input_mapper::keycode_to_scancode;
use core_protocol::{ButtonState, InputEvent};
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use winit::keyboard::KeyCode;

#[derive(Default, Debug)]
pub(crate) struct Report {
    pub win: u32,
    pub alt_tab: u32,
    pub missed: u32,
    pub error: Option<String>,
    pub installed: bool,
}

struct Route {
    report: Report,
    running: Arc<AtomicBool>,
    window: HWND,
    tx: UnboundedSender<InputEvent>,
    down: [bool; KEYS.len()],
}

// Suppressing Alt and Win locally also prevents Windows from handling
// their combinations. Keep Tab on the same path for ordered Alt+Tab.
const KEYS: [(VIRTUAL_KEY, KeyCode); 5] = [
    (VK_LWIN, KeyCode::SuperLeft),
    (VK_RWIN, KeyCode::SuperRight),
    (VK_LMENU, KeyCode::AltLeft),
    (VK_RMENU, KeyCode::AltRight),
    (VK_TAB, KeyCode::Tab),
];

impl Route {
    fn forward(&mut self, vk: u32, up: bool) -> bool {
        let Some(i) = KEYS.iter().position(|(key, _)| u32::from(key.0) == vk) else {
            return false;
        };
        if up && !self.down[i] {
            return false;
        }
        let Some((scan_code, is_extended)) = keycode_to_scancode(KEYS[i].1) else {
            return false;
        };
        let state = if up {
            ButtonState::Released
        } else {
            ButtonState::Pressed
        };
        if self
            .tx
            .send(InputEvent::Keyboard {
                scan_code,
                is_extended,
                state,
            })
            .is_err()
        {
            return false;
        }
        if !up && !self.down[i] {
            match KEYS[i].1 {
                KeyCode::SuperLeft | KeyCode::SuperRight => self.report.win += 1,
                KeyCode::Tab
                    if KEYS.iter().zip(self.down).any(|((_, k), down)| {
                        down && matches!(k, KeyCode::AltLeft | KeyCode::AltRight)
                    }) =>
                {
                    self.report.alt_tab += 1
                }
                _ => {}
            }
        }
        self.down[i] = !up;
        true
    }

    fn release(&mut self) {
        for (vk, _) in KEYS {
            self.forward(vk.0.into(), true);
        }
    }
}

thread_local! {
    static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
}

unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && l.0 != 0 {
        // SAFETY: HC_ACTION provides a KBDLLHOOKSTRUCT valid only during this callback.
        let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        if !key.flags.contains(LLKHF_INJECTED)
            && ROUTE
                .try_with(|slot| {
                    let Ok(mut slot) = slot.try_borrow_mut() else {
                        return false;
                    };
                    let Some(route) = slot.as_mut() else {
                        return false;
                    };
                    if !route.running.load(Ordering::Acquire) {
                        return false;
                    }
                    // SAFETY: no arguments, the handle is compared only, never dereferenced.
                    (unsafe { GetForegroundWindow() }) == route.window
                        && route.forward(key.vkCode, key.flags.contains(LLKHF_UP))
                })
                .unwrap_or(false)
        {
            return LRESULT(1);
        }
    }
    // SAFETY: pass the original callback parameters unchanged. Windows ignores hhk.
    unsafe { CallNextHookEx(None, code, w, l) }
}

pub(super) struct ShortcutHook {
    running: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    worker: Option<JoinHandle<Report>>,
}

impl ShortcutHook {
    pub(super) fn install(window: HWND, tx: UnboundedSender<InputEvent>) -> std::io::Result<Self> {
        // Only compare the value with the foreground HWND. Never access the window across threads.
        let address = window.0 as usize;
        let running = Arc::new(AtomicBool::new(true));
        let thread_id = Arc::new(AtomicU32::new(0));
        let active = running.clone();
        let id = thread_id.clone();
        let worker = thread::Builder::new()
            .name("rw-shortcuts".into())
            .spawn(move || {
                let route = Route {
                    report: Report::default(),
                    running: active.clone(),
                    window: HWND(address as *mut _),
                    tx,
                    down: [false; KEYS.len()],
                };
                ROUTE.set(Some(route));
                let result = pump(&active, &id);
                let mut report = ROUTE
                    .take()
                    .map(|mut route| {
                        route.release();
                        route.report
                    })
                    .unwrap_or_default();
                if let Err(e) = result {
                    report.error = Some(e.to_string());
                }
                report
            })?;
        Ok(Self {
            running,
            thread_id,
            worker: Some(worker),
        })
    }

    pub(super) fn finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(super) fn stop(&mut self) -> Report {
        let Some(worker) = self.worker.take() else {
            return Report::default();
        };
        self.running.store(false, Ordering::Release);
        let id = self.thread_id.load(Ordering::Acquire);
        if id != 0 && !worker.is_finished() {
            // SAFETY: WM_NULL carries no pointers and only wakes the worker's message queue.
            if let Err(e) = unsafe { PostThreadMessageW(id, WM_NULL, WPARAM(0), LPARAM(0)) } {
                tracing::debug!("Shortcut wake failed, using bounded wait: {e}");
            }
        }
        worker.join().unwrap_or_else(|_| Report {
            error: Some("Сбой потока ввода".into()),
            ..Report::default()
        })
    }
}

impl Drop for ShortcutHook {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Installed(HHOOK);
impl Drop for Installed {
    fn drop(&mut self) {
        // SAFETY: this worker alone owns the handle and unhooks before its message queue exits.
        if let Err(e) = unsafe { UnhookWindowsHookEx(self.0) } {
            tracing::error!("UnhookWindowsHookEx: {e}");
            ROUTE.with_borrow_mut(|r| {
                if let Some(r) = r {
                    r.report.error = Some(e.to_string())
                }
            });
        }
    }
}

fn pump(active: &AtomicBool, id: &AtomicU32) -> windows::core::Result<()> {
    let mut msg = MSG::default();
    // SAFETY: initialize this thread's message queue before publishing its ID. msg is writable.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: returns the ID of this live worker; used only for a pointer-free wakeup.
    id.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    if !active.load(Ordering::Acquire) {
        return Ok(());
    }
    // SAFETY: the executable module and static callback outlive the worker.
    let module = unsafe { GetModuleHandleW(None) }?;
    // SAFETY: the thread owns ROUTE and pumps messages until the RAII guard unhooks.
    let _guard =
        Installed(unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(callback), module, 0) }?);
    ROUTE.with_borrow_mut(|r| {
        if let Some(r) = r {
            r.report.installed = true
        }
    });
    while active.load(Ordering::Acquire) {
        // SAFETY: no external handles. Sent hook callbacks wake the queue immediately.
        if unsafe { MsgWaitForMultipleObjectsEx(None, 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
            == WAIT_FAILED
        {
            return Err(windows::core::Error::from_win32());
        }
        // SAFETY: PeekMessage dispatches pending sent callbacks on this thread. It owns no windows.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_route() -> (Route, tokio::sync::mpsc::UnboundedReceiver<InputEvent>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let route = Route {
            report: Report::default(),
            running: Arc::new(AtomicBool::new(true)),
            window: HWND::default(),
            tx,
            down: [false; KEYS.len()],
        };
        (route, rx)
    }

    #[test]
    fn report_counts_chords_once_and_ignores_plain_tab() {
        let (mut route, _rx) = test_route();
        for key in [VK_TAB, VK_RMENU, VK_TAB, VK_RWIN] {
            for _ in 0..3 {
                assert!(route.forward(key.0.into(), false));
            }
            if key != VK_RMENU {
                assert!(route.forward(key.0.into(), true));
            }
        }
        route.release();
        assert_eq!((route.report.win, route.report.alt_tab), (1, 1));
        assert!(!route.down.contains(&true));
    }

    #[test]
    fn closed_stream_does_not_consume_keys() {
        let (mut route, rx) = test_route();
        drop(rx);
        assert!(!route.forward(VK_LWIN.0.into(), false));
        assert_eq!(route.report.win, 0);
        assert!(!route.down.contains(&true));
    }

    #[test]
    fn shortcut_order_and_hud_release() {
        let (mut route, mut rx) = test_route();
        assert!(!route.forward(VK_O.0.into(), false));
        for vk in [VK_LMENU, VK_TAB] {
            assert!(route.forward(vk.0.into(), false))
        }
        assert!(route.forward(VK_TAB.0.into(), true));
        route.release();
        for (scan, state_expected) in [
            (0x38, ButtonState::Pressed),
            (0xf, ButtonState::Pressed),
            (0xf, ButtonState::Released),
            (0x38, ButtonState::Released),
        ] {
            assert!(
                matches!(rx.try_recv(),Ok(InputEvent::Keyboard{scan_code,state,is_extended:false}) if scan_code==scan && state==state_expected)
            );
        }
        for vk in [VK_LWIN, VK_RWIN] {
            assert!(route.forward(vk.0.into(), false));
            route.release();
            for expected in [ButtonState::Pressed, ButtonState::Released] {
                assert!(
                    matches!(rx.try_recv(),Ok(InputEvent::Keyboard{is_extended:true,state,..}) if state==expected)
                );
            }
        }
        assert_eq!((route.report.win, route.report.alt_tab), (2, 1));
        assert!(rx.try_recv().is_err());
    }
}
