use crate::input_mapper::keycode_to_scancode;
use core_protocol::{ButtonState, InputEvent};
use host_server::host_input::injector::REMOTE_WARD_KEYBOARD_TAG;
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
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use winit::keyboard::KeyCode;

#[derive(Default, Debug)]
pub(crate) struct Report {
    pub win: u32,
    pub alt_tab: u32,
    pub missed: u32,
    pub received: u32,
    pub focus_rejected: u32,
    pub filtered: u32,
    pub failed_send: u32,
    pub remapped: u32,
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
    fn handle(&mut self, foreground: HWND, key: &KBDLLHOOKSTRUCT) -> bool {
        if !self.running.load(Ordering::Acquire) {
            return false;
        }
        let up = key.flags.contains(LLKHF_UP);
        let modifier = !up
            && [VK_MENU, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN]
                .iter()
                .any(|k| u32::from(k.0) == key.vkCode);
        if modifier {
            self.report.received += 1;
        }
        if foreground != self.window {
            if modifier {
                self.report.focus_rejected += 1;
            }
            return false;
        }
        if key.flags.contains(LLKHF_LOWER_IL_INJECTED)
            || key.dwExtraInfo == REMOTE_WARD_KEYBOARD_TAG
        {
            if modifier {
                self.report.filtered += 1;
            }
            return false;
        }
        let vk = if key.vkCode == u32::from(VK_MENU.0) {
            if key.flags.contains(LLKHF_EXTENDED) {
                VK_RMENU.0.into()
            } else {
                VK_LMENU.0.into()
            }
        } else {
            key.vkCode
        };
        let handled = self.forward(vk, up);
        if modifier && !handled {
            self.report.failed_send += 1;
        }
        if handled && !up && key.flags.contains(LLKHF_INJECTED) {
            self.report.remapped += 1;
        }
        handled
    }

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

/// Explicit HUD commands use the same session queue, without injecting laptop input.
pub(super) fn hud_shortcut(tx: &UnboundedSender<InputEvent>, switch: bool) -> bool {
    use KeyCode::{AltLeft, SuperLeft, Tab};
    let chord: &[KeyCode] = if switch {
        &[AltLeft, Tab]
    } else {
        &[SuperLeft]
    };
    for (key, state) in chord
        .iter()
        .map(|k| (k, ButtonState::Pressed))
        .chain(chord.iter().rev().map(|k| (k, ButtonState::Released)))
    {
        let Some((scan_code, is_extended)) = keycode_to_scancode(*key) else {
            return false;
        };
        if tx
            .send(InputEvent::Keyboard {
                scan_code,
                is_extended,
                state,
            })
            .is_err()
        {
            return false;
        }
    }
    true
}

thread_local! {
    static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
}

fn keyboard_focus() -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: zero selects the foreground input queue. info is initialized with
    // the SDK size and remains writable until the call returns.
    if unsafe { GetGUIThreadInfo(0, &mut info) }.is_ok() {
        return info.hwndFocus;
    }
    // SAFETY: no pointer arguments. Compare only; never dereference the handle.
    unsafe { GetForegroundWindow() }
}

unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Windows supplies a live KBDLLHOOKSTRUCT for HC_ACTION. No pointer escapes.
    unsafe { dispatch(code, l, keyboard_focus, || CallNextHookEx(None, code, w, l)) }
}

unsafe fn dispatch(
    code: i32,
    l: LPARAM,
    foreground: impl FnOnce() -> HWND,
    next: impl FnOnce() -> LRESULT,
) -> LRESULT {
    if code == HC_ACTION as i32 && l.0 != 0 {
        // SAFETY: the caller keeps the hook structure alive for this dispatch.
        let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        if key.vkCode != u32::from(VK_MENU.0)
            && !KEYS.iter().any(|(vk, _)| u32::from(vk.0) == key.vkCode)
        {
            return next();
        }
        if ROUTE
            .try_with(|slot| {
                let Ok(mut slot) = slot.try_borrow_mut() else {
                    return false;
                };
                let Some(route) = slot.as_mut() else {
                    return false;
                };
                route.handle(foreground(), key)
            })
            .unwrap_or(false)
        {
            return LRESULT(1);
        }
    }
    next()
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
        self.running.store(false, Ordering::SeqCst);
        let id = self.thread_id.load(Ordering::SeqCst);
        if id != 0 && !worker.is_finished() {
            // SAFETY: WM_NULL carries no pointers and only wakes the worker's message queue.
            if let Err(e) = unsafe { PostThreadMessageW(id, WM_NULL, WPARAM(0), LPARAM(0)) } {
                tracing::warn!("Shortcut wake failed: {e}");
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

struct WakeTimer(usize);

impl Drop for WakeTimer {
    fn drop(&mut self) {
        // SAFETY: this queue owns the timer returned by SetTimer with a null HWND.
        if let Err(e) = unsafe { KillTimer(None, self.0) } {
            tracing::warn!("Failed to release shortcut wake timer: {e}");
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
    id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    if !active.load(Ordering::SeqCst) {
        return Ok(());
    }
    // SAFETY: a thread-local timer without a window or callback only posts WM_TIMER.
    // It wakes GetMessage if posting WM_NULL fails during shutdown.
    let timer = unsafe { SetTimer(None, 0, 100, None) };
    if timer == 0 {
        return Err(windows::core::Error::from_win32());
    }
    let _timer = WakeTimer(timer);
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
    while active.load(Ordering::SeqCst) {
        // SAFETY: msg is writable. This thread owns no windows. GetMessage dispatches
        // sent hook notifications while blocked; stop posts WM_NULL to wake it.
        match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
            -1 => return Err(windows::core::Error::from_win32()),
            0 => break,
            _ => {}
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
    fn callback_suppresses_shortcuts_only_while_route_exists() {
        let (route, mut rx) = test_route();
        let invoke = |vk: VIRTUAL_KEY, flags: KBDLLHOOKSTRUCT_FLAGS| {
            let key = KBDLLHOOKSTRUCT {
                vkCode: vk.0.into(),
                flags,
                ..Default::default()
            };
            // SAFETY: key lives until the synchronous return. No OS hook is installed.
            unsafe {
                dispatch(
                    HC_ACTION as i32,
                    LPARAM(std::ptr::addr_of!(key) as isize),
                    HWND::default,
                    || LRESULT(0),
                )
            }
        };
        assert_eq!(invoke(VK_LWIN, LLKHF_EXTENDED), LRESULT(0));
        ROUTE.set(Some(route));
        for (vk, flags) in [
            (VK_LWIN, LLKHF_EXTENDED),
            (VK_LWIN, LLKHF_EXTENDED | LLKHF_UP),
            (VK_LMENU, KBDLLHOOKSTRUCT_FLAGS(0)),
            (VK_TAB, LLKHF_ALTDOWN),
            (VK_TAB, LLKHF_ALTDOWN | LLKHF_UP),
            (VK_LMENU, LLKHF_UP),
        ] {
            assert_eq!(invoke(vk, flags), LRESULT(1));
            assert!(rx.try_recv().is_ok());
        }
        assert_eq!(invoke(VK_O, KBDLLHOOKSTRUCT_FLAGS(0)), LRESULT(0));
        ROUTE.take();
        assert_eq!(invoke(VK_TAB, LLKHF_ALTDOWN), LRESULT(0));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn scoped_callback_handles_physical_and_remapped_input() {
        let (mut route, mut rx) = test_route();
        let mut key = KBDLLHOOKSTRUCT {
            vkCode: VK_LWIN.0.into(),
            flags: LLKHF_EXTENDED,
            ..Default::default()
        };
        let win = route.window;
        assert!(!route.handle(HWND(std::ptr::dangling_mut()), &key));
        key.dwExtraInfo = REMOTE_WARD_KEYBOARD_TAG;
        key.flags |= LLKHF_INJECTED;
        assert!(!route.handle(win, &key));
        key.dwExtraInfo = 0;
        key.flags |= LLKHF_LOWER_IL_INJECTED;
        assert!(!route.handle(win, &key));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            (
                route.report.received,
                route.report.focus_rejected,
                route.report.filtered
            ),
            (3, 1, 2)
        );
        key.flags = LLKHF_EXTENDED;
        assert!(route.handle(win, &key));
        key.flags |= LLKHF_UP;
        assert!(route.handle(win, &key));
        key.flags = LLKHF_INJECTED;
        key.vkCode = VK_MENU.0.into();
        assert!(route.handle(win, &key));
        key.vkCode = VK_TAB.0.into();
        key.flags = LLKHF_ALTDOWN;
        assert!(route.handle(win, &key));
        assert_eq!(
            (
                route.report.win,
                route.report.alt_tab,
                route.report.remapped
            ),
            (1, 1, 1)
        );
        route.running.store(false, Ordering::Release);
        assert!(!route.handle(win, &key));
        route.release();
        assert!(!route.down.contains(&true));
    }

    #[test]
    fn hud_commands_are_balanced() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(hud_shortcut(&tx, false));
        assert!(hud_shortcut(&tx, true));
        use ButtonState::{Pressed, Released};
        for (code, expected) in [
            (0x5b, Pressed),
            (0x5b, Released),
            (0x38, Pressed),
            (0x0f, Pressed),
            (0x0f, Released),
            (0x38, Released),
        ] {
            assert!(
                matches!(rx.try_recv(),Ok(InputEvent::Keyboard{scan_code,state,is_extended}) if scan_code==code && state==expected && is_extended==(code==0x5b))
            );
        }
        assert!(rx.try_recv().is_err());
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
