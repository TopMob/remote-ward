use crate::input_mapper::keycode_to_scancode;
use core_protocol::InputEvent;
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
    UI::WindowsAndMessaging::*,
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
    pub error: Option<String>,
    pub installed: bool,
}

struct Route {
    report: Report,
    running: Arc<AtomicBool>,
    window: HWND,
    tx: UnboundedSender<InputEvent>,
    open_hud: Arc<AtomicBool>,
    down: [[bool; 256]; 2],
}

impl Route {
    fn handle(&mut self, foreground: HWND, key: &KBDLLHOOKSTRUCT, is_down: bool) -> bool {
        if !self.running.load(Ordering::Acquire) || self.open_hud.load(Ordering::Acquire) {
            return false;
        }
        let scan = match key.scanCode {
            0 | 0xe0 | 0xe1 | 256.. => return false,
            code => code as u16,
        };
        let extended = key.flags.contains(LLKHF_EXTENDED);
        let modifier = is_down && (scan == 0x38 || extended && matches!(scan, 0x5b | 0x5c));
        self.report.received += u32::from(modifier);
        if foreground != self.window {
            self.report.focus_rejected += u32::from(modifier);
            return false;
        }
        if key.flags.contains(LLKHF_INJECTED)
            || key.flags.contains(LLKHF_LOWER_IL_INJECTED)
            || key.dwExtraInfo == REMOTE_WARD_KEYBOARD_TAG
        {
            self.report.filtered += u32::from(modifier);
            return false;
        }

        let held = self.down[extended as usize][scan as usize];
        // Let Windows see releases for keys pressed before focus/capture.
        if !is_down && !held {
            return false;
        }
        let ctrl = self.down[0][0x1d] || self.down[1][0x1d];
        let shift = self.down[0][0x2a] || self.down[0][0x36];
        let alt = self.down[0][0x38] || self.down[1][0x38];
        match (scan, extended) {
            (0x42, false) => return false, // F8 stays with winit.
            (0x53, true) if ctrl && alt && !held => return false,
            (0x18, false) if ctrl && shift && !held => {
                self.open_hud.store(true, Ordering::Release);
                return true;
            }
            _ => {}
        }
        if self
            .tx
            .send(InputEvent::keyboard(scan, is_down, extended))
            .is_err()
        {
            self.report.failed_send += 1;
            return false;
        }
        if is_down && !held {
            match (scan, extended) {
                (0x5b | 0x5c, true) => self.report.win += 1,
                (0x0f, false) if alt => self.report.alt_tab += 1,
                _ => {}
            }
        }
        self.down[extended as usize][scan as usize] = is_down;
        true
    }

    fn release(&mut self) {
        for (extended, keys) in self.down.iter_mut().enumerate() {
            for (scan, held) in keys.iter_mut().enumerate() {
                if std::mem::take(held)
                    && self
                        .tx
                        .send(InputEvent::keyboard(scan as u16, false, extended != 0))
                        .is_err()
                {
                    self.report.failed_send += 1;
                }
            }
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
    for (key, is_down) in chord
        .iter()
        .map(|k| (k, true))
        .chain(chord.iter().rev().map(|k| (k, false)))
    {
        let Some((scan_code, is_extended)) = keycode_to_scancode(*key) else {
            return false;
        };
        if tx
            .send(InputEvent::Keyboard {
                scan_code,
                is_extended,
                is_down,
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

/// winit can receive events passed through by the low-level hook, including
/// SendInput on a loopback connection. Never feed these back to the host.
pub(super) fn injected_window_input() -> bool {
    use windows::Win32::UI::Input::{
        GetCurrentInputMessageSource, IMO_INJECTED, IMO_SYSTEM, INPUT_MESSAGE_SOURCE,
    };
    let mut source = INPUT_MESSAGE_SOURCE::default();
    // SAFETY: both calls query the current UI thread's message. The output
    // structure is writable and its address is only used during this call.
    unsafe {
        GetMessageExtraInfo().0 as usize == REMOTE_WARD_KEYBOARD_TAG
            || (GetCurrentInputMessageSource(&mut source).is_ok()
                && matches!(source.originId, IMO_INJECTED | IMO_SYSTEM))
    }
}

fn keyboard_focus() -> HWND {
    // winit focus gates the worker lifetime. Check the top-level window as
    // well, since focus loss may still be queued on the UI thread.
    // SAFETY: no pointer arguments. Compare only; never dereference the handle.
    unsafe { GetForegroundWindow() }
}

unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Windows supplies a live KBDLLHOOKSTRUCT for HC_ACTION. No pointer escapes.
    unsafe {
        dispatch(code, w, l, keyboard_focus, || {
            CallNextHookEx(None, code, w, l)
        })
    }
}

unsafe fn dispatch(
    code: i32,
    w: WPARAM,
    l: LPARAM,
    foreground: impl FnOnce() -> HWND,
    next: impl FnOnce() -> LRESULT,
) -> LRESULT {
    if code == HC_ACTION as i32 && l.0 != 0 {
        // SAFETY: the caller keeps the hook structure alive for this dispatch.
        let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let is_down = match w.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return next(),
        };
        if ROUTE
            .try_with(|slot| {
                let Ok(mut slot) = slot.try_borrow_mut() else {
                    return false;
                };
                let Some(route) = slot.as_mut() else {
                    return false;
                };
                route.handle(foreground(), key, is_down)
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
    open_hud: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    worker: Option<JoinHandle<Report>>,
}

impl ShortcutHook {
    pub(super) fn install(window: HWND, tx: UnboundedSender<InputEvent>) -> std::io::Result<Self> {
        // Only compare the value with the foreground HWND. Never access the window across threads.
        let address = window.0 as usize;
        let running = Arc::new(AtomicBool::new(true));
        let thread_id = Arc::new(AtomicU32::new(0));
        let open_hud = Arc::new(AtomicBool::new(false));
        let request = open_hud.clone();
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
                    open_hud: request,
                    down: [[false; 256]; 2],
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
            open_hud,
            thread_id,
            worker: Some(worker),
        })
    }

    pub(super) fn hud_requested(&self) -> bool {
        self.open_hud.load(Ordering::Acquire)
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
            _ => {
                // SAFETY: GetMessageW returned a valid message from this worker's queue.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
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
            open_hud: Arc::new(AtomicBool::new(false)),
            down: [[false; 256]; 2],
        };
        (route, rx)
    }

    fn key(scan: u32, flags: KBDLLHOOKSTRUCT_FLAGS) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT {
            scanCode: scan,
            flags,
            ..Default::default()
        }
    }

    fn invoke(msg: u32, key: KBDLLHOOKSTRUCT) -> LRESULT {
        // SAFETY: key lives until the synchronous return. No OS hook is installed.
        unsafe {
            dispatch(
                HC_ACTION as i32,
                WPARAM(msg as usize),
                LPARAM(std::ptr::addr_of!(key) as isize),
                HWND::default,
                || LRESULT(0),
            )
        }
    }

    #[test]
    fn callback_suppresses_shortcuts_only_while_route_exists() {
        let (route, mut rx) = test_route();
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(0));
        ROUTE.set(Some(route));
        let plain = KBDLLHOOKSTRUCT_FLAGS(0);
        for (msg, scan, flags, down) in [
            (WM_KEYDOWN, 0x5b, LLKHF_EXTENDED, true),
            (WM_KEYDOWN, 0x20, plain, true),
            (WM_KEYUP, 0x20, LLKHF_UP, false),
            (WM_KEYUP, 0x5b, LLKHF_EXTENDED | LLKHF_UP, false),
            (WM_SYSKEYDOWN, 0x38, plain, true),
            (WM_SYSKEYDOWN, 0x0f, LLKHF_ALTDOWN, true),
            (WM_SYSKEYUP, 0x0f, LLKHF_ALTDOWN | LLKHF_UP, false),
            (WM_SYSKEYUP, 0x38, LLKHF_UP, false),
        ] {
            assert_eq!(invoke(msg, key(scan, flags)), LRESULT(1));
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(scan as u16, down, flags.contains(LLKHF_EXTENDED))
            );
        }
        assert_eq!(invoke(WM_NULL, key(0x20, plain)), LRESULT(0));
        assert!(rx.try_recv().is_err());
        let report = ROUTE.take().unwrap().report;
        assert_eq!((report.win, report.alt_tab), (1, 1));
    }

    #[test]
    fn injected_unfocused_and_inactive_events_pass_through() {
        let (mut route, mut rx) = test_route();
        let win = route.window;
        let mut event = key(0x5b, LLKHF_EXTENDED);
        assert!(!route.handle(HWND(std::ptr::dangling_mut()), &event, true));
        for flag in [LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED] {
            assert!(!route.handle(win, &key(0x5b, flag), true));
        }
        event.dwExtraInfo = REMOTE_WARD_KEYBOARD_TAG;
        assert!(!route.handle(win, &event, true));
        route.running.store(false, Ordering::Release);
        assert!(!route.handle(win, &key(0x38, LLKHF_ALTDOWN), true));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn release_clears_both_sides_and_repeats_once() {
        let (mut route, mut rx) = test_route();
        for extended in [false, true] {
            let flags = if extended {
                LLKHF_EXTENDED
            } else {
                KBDLLHOOKSTRUCT_FLAGS(0)
            };
            for _ in 0..2 {
                assert!(route.handle(route.window, &key(0x38, flags), true));
                assert_eq!(
                    rx.try_recv().unwrap(),
                    InputEvent::keyboard(0x38, true, extended)
                );
            }
        }
        route.release();
        route.release();
        for extended in [false, true] {
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(0x38, false, extended)
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn hud_and_monitor_controls_stay_local() {
        let (mut route, mut rx) = test_route();
        let plain = KBDLLHOOKSTRUCT_FLAGS(0);
        assert!(!route.handle(route.window, &key(0x42, plain), true));
        for scan in [0x1d, 0x36] {
            assert!(route.handle(route.window, &key(scan, plain), true));
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(scan as u16, true, false)
            );
        }
        assert!(route.handle(route.window, &key(0x18, plain), true));
        assert!(route.open_hud.load(Ordering::Acquire));
        assert!(!route.handle(route.window, &key(0x20, plain), true));
        assert!(rx.try_recv().is_err());
        route.release();
        for scan in [0x1d, 0x36] {
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(scan, false, false)
            );
        }
    }

    #[test]
    fn ctrl_alt_delete_does_not_forward_delete() {
        let (mut route, mut rx) = test_route();
        for scan in [0x1d, 0x38] {
            assert!(route.handle(route.window, &key(scan, LLKHF_EXTENDED), true));
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(scan as u16, true, true)
            );
        }
        for down in [true, false] {
            assert!(!route.handle(route.window, &key(0x53, LLKHF_EXTENDED), down));
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn closed_stream_does_not_consume_keys() {
        let (mut route, rx) = test_route();
        drop(rx);
        assert!(!route.handle(route.window, &key(0x5b, LLKHF_EXTENDED), true));
        assert!(!route.down[1][0x5b]);
    }

    #[test]
    fn hud_commands_are_balanced() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(hud_shortcut(&tx, false));
        assert!(hud_shortcut(&tx, true));
        for (code, down) in [
            (0x5b, true),
            (0x5b, false),
            (0x38, true),
            (0x0f, true),
            (0x0f, false),
            (0x38, false),
        ] {
            assert_eq!(
                rx.try_recv().unwrap(),
                InputEvent::keyboard(code, down, code == 0x5b)
            );
        }
        assert!(rx.try_recv().is_err());
    }
}
