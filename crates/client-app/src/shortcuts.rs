use super::InputSender;
use crate::config::Binding;
use crate::input_mapper::keycode_to_scancode;
use core_protocol::InputEvent;
use host_server::host_input::injector::REMOTE_WARD_KEYBOARD_TAG;
use parking_lot::Mutex;
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{
            GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        },
    },
    UI::{Input::KeyboardAndMouse::VK_LCONTROL, WindowsAndMessaging::*},
};
use winit::keyboard::KeyCode;

#[cfg(test)]
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Report {
    pub win: u64,
    pub win_d: u64,
    pub alt_tab: u64,
    pub fallback: u64,
    pub missed: u64,
    pub received: u64,
    pub focus_rejected: u64,
    pub filtered: u64,
    pub invalid: u64,
    pub suppressed: u64,
    pub failed_send: u64,
}

const ALTGR_SYNTHETIC_LCTRL_SCAN: u32 = 0x21d;
const ACTIVE_TIMER_MS: u32 = 100;
const IDLE_TIMER_MS: u32 = 500;

#[derive(Clone, Copy)]
struct ForwardOutcome {
    #[cfg(test)]
    handled: bool,
    suppress: bool,
    wake: bool,
}

impl ForwardOutcome {
    const NONE: Self = Self {
        #[cfg(test)]
        handled: false,
        suppress: false,
        wake: false,
    };

    const SUPPRESSED: Self = Self {
        #[cfg(test)]
        handled: true,
        suppress: true,
        wake: false,
    };

    const fn handled(suppress: bool, wake: bool) -> Self {
        Self {
            #[cfg(test)]
            handled: true,
            suppress,
            wake,
        }
    }
}

struct Route {
    menu: Binding,
    monitor: Binding,

    monitor_held: bool,
    monitor_from_hook: bool,
    menu_held: bool,
    menu_from_hook: bool,
    fake_lctrl_down: bool,
    #[cfg(test)]
    report: Report,
    tx: Option<InputSender>,
    down: [[bool; 256]; 2],
    hook_down: [[bool; 256]; 2],
}

impl Default for Route {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            report: Report::default(),
            menu: crate::config::AppConfig::default().menu(),
            monitor: crate::config::AppConfig::default().monitor(),

            monitor_held: false,
            monitor_from_hook: false,
            menu_held: false,
            menu_from_hook: false,
            fake_lctrl_down: false,
            tx: None,
            down: [[false; 256]; 2],
            hook_down: [[false; 256]; 2],
        }
    }
}

impl Route {
    fn hook(
        &mut self,
        focused: bool,
        key: &KBDLLHOOKSTRUCT,
        is_down: bool,
        pending_hud: bool,
        capture: &Capture,
    ) -> ForwardOutcome {
        #[cfg(test)]
        {
            self.report.received += 1;
        }
        if !focused {
            #[cfg(test)]
            {
                self.report.focus_rejected += 1;
            }
            return ForwardOutcome::NONE;
        }
        if key.flags.contains(LLKHF_INJECTED)
            || key.flags.contains(LLKHF_LOWER_IL_INJECTED)
            || key.dwExtraInfo == REMOTE_WARD_KEYBOARD_TAG
        {
            #[cfg(test)]
            {
                self.report.filtered += 1;
            }
            return ForwardOutcome::NONE;
        }
        if key.scanCode == ALTGR_SYNTHETIC_LCTRL_SCAN && key.vkCode == u32::from(VK_LCONTROL.0) {
            if is_down {
                if pending_hud {
                    return ForwardOutcome::NONE;
                }
                self.fake_lctrl_down = true;
                #[cfg(test)]
                {
                    self.report.suppressed += 1;
                }
                return ForwardOutcome::SUPPRESSED;
            }
            if std::mem::take(&mut self.fake_lctrl_down) {
                #[cfg(test)]
                {
                    self.report.suppressed += 1;
                }
                return ForwardOutcome::SUPPRESSED;
            }
            return ForwardOutcome::NONE;
        }
        let scan = match key.scanCode {
            0 | 0xe0 | 0xe1 | 256.. => {
                #[cfg(test)]
                {
                    self.report.invalid += 1;
                }
                return ForwardOutcome::NONE;
            }
            code => code as u16,
        };
        let extended = key.flags.contains(LLKHF_EXTENDED);
        let outcome = if pending_hud {
            self.pending_hud_event(scan, extended, is_down, true)
        } else {
            self.forward(scan, extended, is_down, true, capture)
        };
        #[cfg(test)]
        if outcome.suppress {
            self.report.suppressed += 1;
        }
        outcome
    }

    fn pending_hud_event(
        &mut self,
        scan: u16,
        extended: bool,
        is_down: bool,
        from_hook: bool,
    ) -> ForwardOutcome {
        if keycode_to_scancode(self.menu.key) == Some((scan, extended)) && self.menu_held {
            let suppress = if is_down {
                from_hook && self.menu_from_hook
            } else {
                self.menu_held = false;
                from_hook && std::mem::take(&mut self.menu_from_hook)
            };
            return ForwardOutcome::handled(suppress, false);
        }
        if keycode_to_scancode(self.monitor.key) == Some((scan, extended)) && self.monitor_held {
            let suppress = if is_down {
                from_hook && self.monitor_from_hook
            } else {
                self.monitor_held = false;
                from_hook && std::mem::take(&mut self.monitor_from_hook)
            };
            return ForwardOutcome::handled(suppress, false);
        }
        if is_down {
            return ForwardOutcome::NONE;
        }
        let Some(&held) = self.down[extended as usize].get(scan as usize) else {
            return ForwardOutcome::NONE;
        };
        if !held {
            return ForwardOutcome::NONE;
        }
        let Some(tx) = &self.tx else {
            return ForwardOutcome::NONE;
        };
        if tx
            .send(InputEvent::keyboard(scan, false, extended))
            .is_err()
        {
            #[cfg(test)]
            {
                self.report.failed_send += 1;
            }
            return ForwardOutcome::NONE;
        }
        self.down[extended as usize][scan as usize] = false;
        let was_from_hook = std::mem::take(&mut self.hook_down[extended as usize][scan as usize]);
        ForwardOutcome::handled(from_hook && was_from_hook, false)
    }

    // Both paths share a single pressed set so a release arriving through the
    // other path still balances a press. Only suppress a key-up in the hook
    // when the matching key-down was suppressed by the hook.
    fn forward(
        &mut self,
        scan: u16,
        extended: bool,
        is_down: bool,
        from_hook: bool,
        capture: &Capture,
    ) -> ForwardOutcome {
        let Some(&held) = self.down[extended as usize].get(scan as usize) else {
            return ForwardOutcome::NONE;
        };
        let monitor_key = keycode_to_scancode(self.monitor.key) == Some((scan, extended));
        if monitor_key && self.monitor_held {
            let suppress = if is_down {
                from_hook && self.monitor_from_hook
            } else {
                self.monitor_held = false;
                from_hook && std::mem::take(&mut self.monitor_from_hook)
            };
            return ForwardOutcome::handled(suppress, false);
        }
        if !is_down && !held {
            return ForwardOutcome::NONE;
        }
        let ctrl = self.down[0][0x1d] || self.down[1][0x1d];
        let shift = self.down[0][0x2a] || self.down[0][0x36];
        let alt = self.down[0][0x38] || self.down[1][0x38];
        let win = self.down[1][0x5b] || self.down[1][0x5c];
        if scan == 0x53 && ctrl && alt && !held {
            return ForwardOutcome::NONE;
        }
        let matches_mods = |b: Binding| !win && (ctrl, shift, alt) == (b.ctrl, b.shift, b.alt);
        if is_down && !held {
            if monitor_key && matches_mods(self.monitor) {
                capture.monitor_pending.store(true, Ordering::Release);
                self.monitor_held = true;
                self.monitor_from_hook = from_hook;
                return ForwardOutcome::handled(from_hook, true);
            }
            if keycode_to_scancode(self.menu.key) == Some((scan, extended))
                && matches_mods(self.menu)
            {
                capture.open_hud.store(true, Ordering::Release);
                self.menu_held = true;
                self.menu_from_hook = from_hook;
                return ForwardOutcome::handled(from_hook, true);
            }
        }
        if is_down && held && from_hook && !self.hook_down[extended as usize][scan as usize] {
            return ForwardOutcome::NONE;
        }
        let Some(tx) = &self.tx else {
            return ForwardOutcome::NONE;
        };
        if tx
            .send(InputEvent::keyboard(scan, is_down, extended))
            .is_err()
        {
            #[cfg(test)]
            {
                self.report.failed_send += 1;
            }
            return ForwardOutcome::NONE;
        }
        #[cfg(test)]
        if is_down && !held {
            match (scan, extended) {
                (0x5b | 0x5c, true) => self.report.win += 1,
                (0x20, false) if win => self.report.win_d += 1,
                (0x0f, false) if alt => self.report.alt_tab += 1,
                _ => {}
            }
        }
        let suppress = if is_down {
            if !held {
                self.down[extended as usize][scan as usize] = true;
                self.hook_down[extended as usize][scan as usize] = from_hook;
            }
            from_hook && self.hook_down[extended as usize][scan as usize]
        } else {
            self.down[extended as usize][scan as usize] = false;
            let was_from_hook =
                std::mem::take(&mut self.hook_down[extended as usize][scan as usize]);
            from_hook && was_from_hook
        };
        ForwardOutcome::handled(suppress, false)
    }

    fn release(&mut self) {
        self.monitor_held = false;
        self.monitor_from_hook = false;
        self.menu_held = false;
        self.menu_from_hook = false;
        self.fake_lctrl_down = false;
        self.hook_down = [[false; 256]; 2];
        let Some(tx) = self.tx.take() else {
            self.down = [[false; 256]; 2];
            return;
        };
        for (extended, keys) in self.down.iter_mut().enumerate() {
            for (scan, held) in keys.iter_mut().enumerate() {
                if std::mem::take(held)
                    && tx
                        .send(InputEvent::keyboard(scan as u16, false, extended != 0))
                        .is_err()
                {
                    #[cfg(test)]
                    {
                        self.report.failed_send += 1;
                    }
                }
            }
        }
    }
}

/// The worker lives for the window lifetime. The sender and pressed keys
/// belong only to the focused stream. No callback waits for the UI thread.
#[derive(Default)]
pub(super) struct Capture {
    enabled: AtomicBool,
    #[cfg(test)]
    installed: AtomicBool,
    open_hud: AtomicBool,
    monitor_pending: AtomicBool,
    pub(super) proxy: std::sync::OnceLock<winit::event_loop::EventLoopProxy<crate::tray::Event>>,
    #[cfg(test)]
    busy: AtomicU64,
    window_presses: AtomicU64,
    #[cfg(test)]
    repairs: AtomicU64,
    route: Mutex<Route>,
}

impl Capture {
    fn wake(&self) {
        if let Some(p) = self.proxy.get() {
            let _ = p.send_event(crate::tray::Event::Wake);
        }
    }
    pub(super) fn configure(&self, cfg: &crate::config::AppConfig) {
        let mut route = self.route.lock();
        route.menu = cfg.menu();
        route.monitor = cfg.monitor();
        route.monitor_held = false;
        route.monitor_from_hook = false;
        route.menu_held = false;
        route.menu_from_hook = false;
    }

    pub(super) fn take_monitor(&self) -> bool {
        self.monitor_pending.swap(false, Ordering::AcqRel)
    }

    pub(super) fn reset(&self) {
        self.pause();
        CALLBACKS.store(0, Ordering::Relaxed);
        #[cfg(test)]
        ROUTED.store(0, Ordering::Relaxed);
        #[cfg(test)]
        self.busy.store(0, Ordering::Relaxed);
        #[cfg(test)]
        self.repairs.store(0, Ordering::Relaxed);
        self.window_presses.store(0, Ordering::Relaxed);
        #[cfg(test)]
        {
            self.route.lock().report = Report::default();
        }
    }

    pub(super) fn resume(&self, tx: &InputSender) {
        if !self.enabled.load(Ordering::Acquire) {
            self.route.lock().tx = Some(tx.clone());
            self.enabled.store(true, Ordering::Release);
            MEASURING.store(true, Ordering::Release);
        }
    }

    pub(super) fn pause(&self) {
        MEASURING.store(false, Ordering::Release);
        if self.enabled.swap(false, Ordering::AcqRel) {
            // Complete any in-flight send before enqueueing all releases.
            self.route.lock().release();
        }
        self.monitor_pending.store(false, Ordering::Release);
        self.open_hud.store(false, Ordering::Release);
    }

    pub(super) fn hud_requested(&self) -> bool {
        self.open_hud.load(Ordering::Acquire)
    }

    fn active(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && !self.hud_requested()
    }

    pub(super) fn window_key(&self, code: KeyCode, down: bool, repeat: bool) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let Some((scan, extended)) = keycode_to_scancode(code) else {
            return;
        };
        let wake = {
            let mut route = self.route.lock();
            if !self.enabled.load(Ordering::Acquire) {
                return;
            }
            if self.hud_requested() {
                let _ = route.pending_hud_event(scan, extended, down, false);
                return;
            }
            if down && !repeat {
                self.window_presses.fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(test)]
            if down
                && !repeat
                && matches!(
                    code,
                    KeyCode::SuperLeft | KeyCode::SuperRight | KeyCode::AltLeft | KeyCode::AltRight
                )
            {
                route.report.missed += 1;
            }
            // Win delivered to winit already belongs to the local shell.
            if down && matches!(code, KeyCode::SuperLeft | KeyCode::SuperRight) {
                return;
            }
            if repeat
                && !route.down[extended as usize]
                    .get(scan as usize)
                    .copied()
                    .unwrap_or(false)
            {
                return;
            }
            let outcome = route.forward(scan, extended, down, false, self);
            #[cfg(test)]
            if outcome.handled {
                route.report.fallback += 1;
            }
            outcome.wake
        };
        if wake {
            self.wake();
        }
    }
}

thread_local! {
    static ROUTE: RefCell<Option<(HWND, Arc<Capture>)>> = const { RefCell::new(None) };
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

// One hook per application. Count before TLS lookup to detect missing callbacks
// separately from rejected events. Never store key identities or timestamps.
static MEASURING: AtomicBool = AtomicBool::new(false);
static CALLBACKS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static ROUTED: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if MEASURING.load(Ordering::Relaxed) {
        CALLBACKS.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: Windows supplies a live KBDLLHOOKSTRUCT for HC_ACTION. No pointer escapes.
    unsafe {
        dispatch(code, w, l, keyboard_focus, || {
            CallNextHookEx(None, code, w, l)
        })
    }
}

/// # Safety
///
/// When `code == HC_ACTION` and `l.0 != 0`, `l.0` must point to a valid,
/// initialized `KBDLLHOOKSTRUCT` that remains live for the duration of the call.
unsafe fn dispatch(
    code: i32,
    w: WPARAM,
    l: LPARAM,
    foreground: impl FnOnce() -> HWND,
    next: impl FnOnce() -> LRESULT,
) -> LRESULT {
    if code == HC_ACTION as i32 && l.0 != 0 {
        let is_down = match w.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return next(),
        };
        if ROUTE
            .try_with(|slot| {
                let Ok(slot) = slot.try_borrow() else {
                    return false;
                };
                let Some((window, capture)) = slot.as_ref() else {
                    return false;
                };
                #[cfg(test)]
                if MEASURING.load(Ordering::Relaxed) {
                    ROUTED.fetch_add(1, Ordering::Relaxed);
                }
                // Do not inspect keys while the launcher, another app or the HUD owns input.
                if !capture.enabled.load(Ordering::Acquire) {
                    return false;
                }
                let focused = foreground() == *window;
                let Some(mut route) = capture.route.try_lock() else {
                    #[cfg(test)]
                    capture.busy.fetch_add(1, Ordering::Relaxed);
                    return false;
                };
                if !capture.enabled.load(Ordering::Acquire) {
                    return false;
                }
                let pending_hud = capture.hud_requested();
                // SAFETY: caller guarantees HC_ACTION provides a live KBDLLHOOKSTRUCT.
                let key = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
                let outcome = route.hook(focused, key, is_down, pending_hud, capture);
                drop(route);
                if outcome.wake {
                    capture.wake();
                }
                outcome.suppress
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
    worker: Option<JoinHandle<windows::core::Result<()>>>,
}

impl ShortcutHook {
    pub(super) fn install(window: HWND, capture: Arc<Capture>) -> std::io::Result<Self> {
        // Only compare the value with the foreground HWND. Never access the window across threads.
        let address = window.0 as usize;
        let running = Arc::new(AtomicBool::new(true));
        let thread_id = Arc::new(AtomicU32::new(0));
        let active = running.clone();
        let id = thread_id.clone();
        let worker = thread::Builder::new()
            .name("rw-shortcuts".into())
            .spawn(move || {
                ROUTE.set(Some((
                    HWND(std::ptr::without_provenance_mut(address)),
                    capture.clone(),
                )));
                let result = pump(&active, &id, &capture);
                #[cfg(test)]
                capture.installed.store(false, Ordering::Release);
                tracing::info!("Keyboard worker stopped");
                ROUTE.take();
                result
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

    pub(super) fn stop(&mut self) -> Option<String> {
        let worker = self.worker.take()?;
        self.running.store(false, Ordering::SeqCst);
        let id = self.thread_id.load(Ordering::SeqCst);
        if id != 0 && !worker.is_finished() {
            // SAFETY: WM_NULL carries no pointers and only wakes the worker's message queue.
            if let Err(e) = unsafe { PostThreadMessageW(id, WM_NULL, WPARAM(0), LPARAM(0)) } {
                tracing::warn!("Shortcut wake failed: {e}");
            }
        }
        match worker.join() {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("Сбой потока ввода".into()),
        }
    }
}

impl Drop for ShortcutHook {
    fn drop(&mut self) {
        if let Some(error) = self.stop() {
            tracing::warn!("Keyboard worker: {error}");
        }
    }
}

struct Installed(HHOOK);

// Keep ownership of the current guard on failure so the pump can retry later.
fn replace_registration<T, E>(current: &mut T, replacement: Result<T, E>) -> Result<(), E> {
    let next = replacement?;
    drop(std::mem::replace(current, next));
    Ok(())
}

impl Drop for Installed {
    fn drop(&mut self) {
        // SAFETY: this worker alone owns the handle and unhooks before its message queue exits.
        match unsafe { UnhookWindowsHookEx(self.0) } {
            Ok(()) => tracing::info!(hook = ?self.0, "Keyboard hook removed"),
            Err(e) => tracing::error!(hook = ?self.0, "UnhookWindowsHookEx: {e}"),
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

/// Windows may silently remove a timed-out low-level hook. Only re-register
/// on the worker after two physical downs through winit without callback
/// activity. A live callback (even a filtered one) rules out hook removal.
#[derive(Default)]
struct HookHealth {
    previous_callbacks: u64,
    previous_presses: u64,
    misses: u64,
    last_attempt: Option<Instant>,
}

impl HookHealth {
    fn needs_repair(&mut self, now: Instant, active: bool, callbacks: u64, presses: u64) -> bool {
        let new_presses = presses.saturating_sub(self.previous_presses);
        let silent = callbacks == self.previous_callbacks;
        let reset_presses = presses < self.previous_presses;
        self.previous_callbacks = callbacks;
        self.previous_presses = presses;
        if !silent || reset_presses {
            self.misses = 0;
            return false;
        }
        self.misses = self.misses.saturating_add(new_presses);
        if !active
            || self.misses < 2
            || self
                .last_attempt
                .is_some_and(|t| now.duration_since(t).as_secs() < 3)
        {
            return false;
        }
        self.last_attempt = Some(now);
        self.misses = 0;
        true
    }
}

fn pump(active: &AtomicBool, id: &AtomicU32, capture: &Capture) -> windows::core::Result<()> {
    let mut msg = MSG::default();
    // SAFETY: applies a standard priority level to this dedicated hook thread.
    if let Err(error) =
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
    {
        tracing::warn!(%error, "Failed to raise shortcut worker thread priority");
    }
    // SAFETY: initialize this thread's message queue before publishing its ID. msg is writable.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: returns the ID of this live worker; used only for a pointer-free wakeup.
    id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    if !active.load(Ordering::SeqCst) {
        return Ok(());
    }
    let mut timer_ms = if capture.active() {
        ACTIVE_TIMER_MS
    } else {
        IDLE_TIMER_MS
    };
    // SAFETY: a thread-local timer without a window or callback only posts WM_TIMER.
    // It wakes GetMessage if posting WM_NULL fails during shutdown.
    let timer = unsafe { SetTimer(None, 0, timer_ms, None) };
    if timer == 0 {
        return Err(windows::core::Error::from_win32());
    }
    let _timer = WakeTimer(timer);
    // SAFETY: the executable module and static callback outlive the worker.
    let module = unsafe { GetModuleHandleW(None) }?;
    // SAFETY: the thread owns ROUTE and pumps messages until the RAII guard unhooks.
    let install =
        || unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(callback), module, 0) }.map(Installed);
    let mut guard = install()?;
    tracing::info!(worker = id.load(Ordering::SeqCst), hook = ?guard.0, "Keyboard hook registered");
    let mut health = HookHealth::default();
    #[cfg(test)]
    capture.installed.store(true, Ordering::Release);
    while active.load(Ordering::SeqCst) {
        // SAFETY: msg is writable. This thread owns no windows. GetMessage dispatches
        // sent hook notifications while blocked; stop posts WM_NULL to wake it.
        match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
            -1 => return Err(windows::core::Error::from_win32()),
            0 => break,
            _ if msg.message == WM_TIMER && msg.wParam.0 == timer => {
                let active_capture = capture.active();
                let desired_ms = if active_capture {
                    ACTIVE_TIMER_MS
                } else {
                    IDLE_TIMER_MS
                };
                if desired_ms != timer_ms {
                    // SAFETY: updates the interval of this worker's existing null-HWND timer.
                    if unsafe { SetTimer(None, timer, desired_ms, None) } != 0 {
                        timer_ms = desired_ms;
                    }
                }
                let now = Instant::now();
                if health.needs_repair(
                    now,
                    active_capture,
                    CALLBACKS.load(Ordering::Relaxed),
                    capture.window_presses.load(Ordering::Relaxed),
                ) {
                    // Install first so a failure cannot leave a gap between hooks.
                    // Both handles belong to this same message loop.
                    match replace_registration(&mut guard, install()) {
                        Ok(()) => {
                            #[cfg(test)]
                            capture.repairs.fetch_add(1, Ordering::Relaxed);
                            tracing::info!(hook = ?guard.0, "Keyboard hook replaced");
                        }
                        Err(error) => {
                            tracing::warn!(hook = ?guard.0, %error, "Keyboard hook replacement failed; keeping previous handle");
                        }
                    }
                }
            }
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
    fn setup() -> (
        Arc<Capture>,
        tokio::sync::mpsc::UnboundedReceiver<super::super::TimedInput>,
    ) {
        let (tx, rx) = InputSender::channel();
        let capture = Arc::new(Capture::default());
        capture.resume(&tx);
        ROUTE.set(Some((HWND::default(), capture.clone())));
        (capture, rx)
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
    fn failed_registration_preserves_guard_until_successful_retry() {
        let original = Arc::new(1);
        let mut guard = original.clone();
        assert_eq!(replace_registration(&mut guard, Err(5)), Err(5));
        assert!(Arc::ptr_eq(&guard, &original));
        assert_eq!(
            replace_registration(&mut guard, Ok::<_, i32>(Arc::new(2))),
            Ok(())
        );
        assert_eq!(Arc::strong_count(&original), 1);
        assert_eq!(*guard, 2);
    }

    #[test]
    fn recovery_requires_silence_and_does_not_loop() {
        let mut h = HookHealth::default();
        let now = Instant::now();
        assert!(!h.needs_repair(now, true, 0, 1));
        assert!(h.needs_repair(now, true, 0, 2));
        assert!(!h.needs_repair(now, true, 0, 5));
        assert!(!h.needs_repair(now, true, 1, 6));
        let later = now + std::time::Duration::from_secs(4);
        assert!(!h.needs_repair(later, true, 1, 7));
        assert!(!h.needs_repair(later, false, 1, 8));
        assert!(h.needs_repair(later, true, 1, 8));
        let reset = later + std::time::Duration::from_secs(4);
        assert!(!h.needs_repair(reset, false, 1, 0));
        assert!(!h.needs_repair(reset, true, 1, 1));
        assert!(h.needs_repair(reset, true, 1, 2));
    }

    #[test]
    #[ignore = "Interactive desktop only: sends one tagged F24 release, run alone"]
    fn win32_callback_reaches_dispatch() {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let capture = Arc::new(Capture::default());
        let mut worker = ShortcutHook::install(HWND::default(), capture.clone()).unwrap();
        let start = Instant::now();
        while !capture.installed.load(Ordering::Acquire)
            && !worker.finished()
            && start.elapsed().as_secs() < 3
        {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(capture.installed.load(Ordering::Acquire));
        let (tx, mut rx) = InputSender::channel();
        capture.reset();
        capture.resume(&tx);
        // Simulate two missed physical downs on the fallback path only.
        // No physical input is captured because the test HWND is null.
        for _ in 0..2 {
            capture.window_key(KeyCode::SuperLeft, true, false);
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while capture.repairs.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(capture.repairs.load(Ordering::Acquire), 1);
        let release = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_F24,
                    dwFlags: KEYEVENTF_KEYUP,
                    dwExtraInfo: REMOTE_WARD_KEYBOARD_TAG,
                    ..Default::default()
                },
            },
        };
        // SAFETY: the initialized INPUT lives for the full synchronous call.
        let sent = unsafe { SendInput(&[release], std::mem::size_of::<INPUT>() as i32) };
        thread::sleep(std::time::Duration::from_millis(150));
        capture.pause();
        let report = capture.route.lock().report;
        let callbacks = CALLBACKS.load(Ordering::Relaxed);
        let routed = ROUTED.load(Ordering::Relaxed);
        eprintln!("sent={sent} callbacks={callbacks} routed={routed} report={report:?}");
        assert_eq!(worker.stop(), None);
        assert!(rx.try_recv().is_err());
        assert_eq!(sent, 1);
        assert!(callbacks > 0 && routed > 0 && report.received > 0);
    }

    #[test]
    fn win32_worker_installs_and_exits_with_capture_disabled() {
        let capture = Arc::new(Capture::default());
        let mut worker = ShortcutHook::install(HWND::default(), capture.clone()).unwrap();
        let start = Instant::now();
        while !capture.installed.load(Ordering::Acquire)
            && !worker.finished()
            && start.elapsed() < std::time::Duration::from_secs(3)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let installed = capture.installed.load(Ordering::Acquire);
        assert!(!capture.active());
        assert_eq!(worker.stop(), None);
        assert!(installed);
        assert!(!capture.installed.load(Ordering::Acquire));
        assert_eq!(capture.route.lock().report.received, 0);
    }

    #[test]
    fn fallback_input_does_not_disable_later_system_shortcuts() {
        let (capture, mut rx) = setup();
        capture.window_key(KeyCode::KeyA, true, false);
        capture.window_key(KeyCode::KeyA, false, false);
        for down in [true, false] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(0x1e, down, false)
            );
        }
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(1));
        assert_eq!(
            invoke(WM_KEYDOWN, key(0x20, KBDLLHOOKSTRUCT_FLAGS(0))),
            LRESULT(1)
        );
        capture.pause();
        for (scan, down) in [(0x5b, true), (0x20, true), (0x20, false), (0x5b, false)] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan, down, scan == 0x5b)
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn callback_suppresses_shortcuts_only_while_route_exists() {
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(0));
        let (_capture, mut rx) = setup();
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
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan as u16, down, flags.contains(LLKHF_EXTENDED))
            );
        }
        assert_eq!(invoke(WM_NULL, key(0x20, plain)), LRESULT(0));
        assert!(rx.try_recv().is_err());
        let report = ROUTE.take().unwrap().1.route.lock().report;
        assert_eq!(
            (report.win_d, report.suppressed, report.received),
            (1, 8, 8)
        );
        assert_eq!((report.win, report.alt_tab), (1, 1));
    }

    #[test]
    fn injected_unfocused_and_inactive_events_pass_through() {
        let (capture, mut rx) = setup();
        let mut event = key(0x5b, LLKHF_EXTENDED);
        ROUTE.set(Some((HWND(std::ptr::dangling_mut()), capture.clone())));
        assert_eq!(invoke(WM_KEYDOWN, event), LRESULT(0));
        ROUTE.set(Some((HWND::default(), capture.clone())));
        for flag in [LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED] {
            assert_eq!(invoke(WM_KEYDOWN, key(0x5b, flag)), LRESULT(0));
        }
        event.dwExtraInfo = REMOTE_WARD_KEYBOARD_TAG;
        assert_eq!(invoke(WM_KEYDOWN, event), LRESULT(0));
        assert_eq!(invoke(WM_KEYDOWN, key(0, LLKHF_EXTENDED)), LRESULT(0));
        capture.pause();
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(0));
        let r = capture.route.lock().report;
        assert_eq!(
            (r.received, r.focus_rejected, r.filtered, r.invalid),
            (5, 1, 3, 1)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn release_clears_both_sides_and_repeats_once() {
        let (capture, mut rx) = setup();
        for extended in [false, true] {
            let flags = if extended {
                LLKHF_EXTENDED
            } else {
                KBDLLHOOKSTRUCT_FLAGS(0)
            };
            for _ in 0..2 {
                assert_eq!(invoke(WM_SYSKEYDOWN, key(0x38, flags)), LRESULT(1));
                assert_eq!(
                    rx.try_recv().unwrap().1,
                    InputEvent::keyboard(0x38, true, extended)
                );
            }
        }
        capture.pause();
        capture.pause();
        for extended in [false, true] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(0x38, false, extended)
            );
        }
        assert!(rx.try_recv().is_err());
        let (tx, mut second) = InputSender::channel();
        capture.reset();
        capture.resume(&tx);
        assert_eq!(invoke(WM_KEYUP, key(0x38, LLKHF_UP)), LRESULT(0));
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(1));
        assert_eq!(
            second.try_recv().unwrap().1,
            InputEvent::keyboard(0x5b, true, true)
        );
        assert_eq!(capture.route.lock().report.received, 2);
    }

    #[test]
    fn custom_shortcuts_survive_save_and_require_exact_modifiers() {
        use crate::config::AppConfig;
        use winit::keyboard::ModifiersState;
        let cfg = AppConfig {
            menu_binding: Some(Binding::new(KeyCode::KeyM, ModifiersState::ALT)),
            monitor_binding: Some(Binding::new(KeyCode::ArrowRight, ModifiersState::CONTROL)),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let (capture, mut rx) = setup();
        capture.configure(&serde_json::from_str(&json).unwrap());
        capture.window_key(KeyCode::ArrowRight, true, false);
        capture.window_key(KeyCode::ArrowRight, false, false);
        assert!(!capture.take_monitor());
        for down in [true, false] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(0x4d, down, true)
            );
        }
        capture.window_key(KeyCode::ControlLeft, true, false);
        capture.window_key(KeyCode::ArrowRight, true, false);
        assert!(capture.take_monitor());
        capture.window_key(KeyCode::ArrowRight, true, true);
        assert!(!capture.take_monitor());
        capture.window_key(KeyCode::ControlLeft, false, false);
        capture.window_key(KeyCode::ArrowRight, false, false);
        capture.window_key(KeyCode::AltLeft, true, false);
        capture.window_key(KeyCode::KeyM, true, false);
        assert!(capture.hud_requested());
        capture.pause();
    }

    #[test]
    fn hud_and_monitor_controls_stay_local() {
        let (capture, mut rx) = setup();
        let plain = KBDLLHOOKSTRUCT_FLAGS(0);
        assert_eq!(invoke(WM_KEYDOWN, key(0x42, plain)), LRESULT(1));
        assert!(capture.take_monitor());
        assert_eq!(invoke(WM_KEYUP, key(0x42, LLKHF_UP)), LRESULT(1));
        for scan in [0x1d, 0x36] {
            assert_eq!(invoke(WM_KEYDOWN, key(scan, plain)), LRESULT(1));
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan as u16, true, false)
            );
        }
        assert_eq!(invoke(WM_KEYDOWN, key(0x18, plain)), LRESULT(1));
        assert!(capture.hud_requested());
        assert_eq!(invoke(WM_KEYDOWN, key(0x20, plain)), LRESULT(0));
        assert!(rx.try_recv().is_err());
        capture.pause();
        for scan in [0x1d, 0x36] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan, false, false)
            );
        }
    }

    #[test]
    fn mixed_paths_share_one_pressed_set_without_disabling_hook() {
        let (capture, mut rx) = setup();
        capture.window_key(KeyCode::AltLeft, true, false);
        assert_eq!(invoke(WM_SYSKEYDOWN, key(0xf, LLKHF_ALTDOWN)), LRESULT(1));
        capture.window_key(KeyCode::Tab, false, false);
        // AltLeft press arrived through the window path, so the hook forwards
        // the release to the remote host without swallowing it locally.
        assert_eq!(invoke(WM_SYSKEYUP, key(0x38, LLKHF_UP)), LRESULT(0));
        capture.pause();
        for (code, down) in [(0x38, true), (0xf, true), (0xf, false), (0x38, false)] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(code, down, false)
            );
        }
        assert!(rx.try_recv().is_err());
        let r = capture.route.lock().report;
        assert_eq!(
            (r.missed, r.fallback, r.alt_tab, r.suppressed),
            (1, 2, 1, 1)
        );
    }

    #[test]
    fn leaked_modifier_down_never_suppresses_repeat_or_release() {
        let (capture, mut rx) = setup();
        let guard = capture.route.lock();
        assert_eq!(
            invoke(WM_KEYDOWN, key(0x1d, KBDLLHOOKSTRUCT_FLAGS(0))),
            LRESULT(0)
        );
        drop(guard);
        capture.window_key(KeyCode::ControlLeft, true, false);
        assert_eq!(
            invoke(WM_KEYDOWN, key(0x1d, KBDLLHOOKSTRUCT_FLAGS(0))),
            LRESULT(0)
        );
        assert_eq!(invoke(WM_KEYUP, key(0x1d, LLKHF_UP)), LRESULT(0));
        capture.window_key(KeyCode::ControlLeft, false, false);
        for down in [true, false] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(0x1d, down, false)
            );
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(capture.busy.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn alt_tab_focus_loss_releases_remote_modifiers_and_ignores_stale_up() {
        let (capture, mut rx) = setup();
        assert_eq!(
            invoke(WM_SYSKEYDOWN, key(0x38, KBDLLHOOKSTRUCT_FLAGS(0))),
            LRESULT(1)
        );
        assert_eq!(invoke(WM_SYSKEYDOWN, key(0x0f, LLKHF_ALTDOWN)), LRESULT(1));
        capture.pause();
        assert_eq!(
            invoke(WM_SYSKEYUP, key(0x0f, LLKHF_ALTDOWN | LLKHF_UP)),
            LRESULT(0)
        );
        assert_eq!(invoke(WM_SYSKEYUP, key(0x38, LLKHF_UP)), LRESULT(0));
        for (scan, down) in [(0x38, true), (0x0f, true), (0x0f, false), (0x38, false)] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan, down, false)
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pending_hud_keeps_menu_held_and_balances_modifier_releases() {
        let (capture, mut rx) = setup();
        let plain = KBDLLHOOKSTRUCT_FLAGS(0);
        assert_eq!(invoke(WM_KEYDOWN, key(0x1d, plain)), LRESULT(1));
        assert_eq!(invoke(WM_KEYDOWN, key(0x2a, plain)), LRESULT(1));
        assert_eq!(invoke(WM_KEYDOWN, key(0x18, plain)), LRESULT(1));
        assert!(capture.hud_requested());
        assert_eq!(invoke(WM_KEYDOWN, key(0x18, plain)), LRESULT(1));
        assert_eq!(invoke(WM_KEYUP, key(0x18, LLKHF_UP)), LRESULT(1));
        assert_eq!(invoke(WM_KEYDOWN, key(0x20, plain)), LRESULT(0));
        assert_eq!(invoke(WM_KEYUP, key(0x2a, LLKHF_UP)), LRESULT(1));
        assert_eq!(invoke(WM_KEYUP, key(0x1d, LLKHF_UP)), LRESULT(1));
        capture.pause();
        for (scan, down) in [(0x1d, true), (0x2a, true), (0x2a, false), (0x1d, false)] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan, down, false)
            );
        }
        assert!(rx.try_recv().is_err());
        let (tx, mut rx2) = InputSender::channel();
        capture.resume(&tx);
        capture.window_key(KeyCode::F8, true, false);
        assert!(capture.take_monitor());
        capture.configure(&crate::config::AppConfig::default());
        assert_eq!(invoke(WM_KEYDOWN, key(0x42, plain)), LRESULT(1));
        assert!(capture.take_monitor());
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn altgr_synthetic_left_ctrl_is_suppressed_without_affecting_physical_ctrl() {
        let (capture, mut rx) = setup();
        let fake_ctrl = |flags| KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_LCONTROL.0),
            scanCode: ALTGR_SYNTHETIC_LCTRL_SCAN,
            flags,
            ..Default::default()
        };
        assert_eq!(invoke(WM_KEYUP, fake_ctrl(LLKHF_UP)), LRESULT(0));
        assert_eq!(
            invoke(WM_KEYDOWN, fake_ctrl(KBDLLHOOKSTRUCT_FLAGS(0))),
            LRESULT(1)
        );
        assert_eq!(invoke(WM_KEYDOWN, key(0x38, LLKHF_EXTENDED)), LRESULT(1));
        assert_eq!(invoke(WM_KEYDOWN, key(0x53, LLKHF_EXTENDED)), LRESULT(1));
        assert_eq!(
            invoke(WM_KEYUP, key(0x53, LLKHF_EXTENDED | LLKHF_UP)),
            LRESULT(1)
        );
        assert_eq!(invoke(WM_KEYUP, fake_ctrl(LLKHF_UP)), LRESULT(1));
        assert_eq!(
            invoke(WM_KEYUP, key(0x38, LLKHF_EXTENDED | LLKHF_UP)),
            LRESULT(1)
        );
        for (scan, ext, down) in [
            (0x38, true, true),
            (0x53, true, true),
            (0x53, true, false),
            (0x38, true, false),
        ] {
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan, down, ext)
            );
        }
        assert!(rx.try_recv().is_err());
        let r = capture.route.lock().report;
        assert_eq!(r.invalid, 0);
        assert_eq!(r.suppressed, 6);
    }

    #[test]
    fn busy_and_closed_routes_do_not_swallow_keys() {
        let (capture, rx) = setup();
        let guard = capture.route.lock();
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(0));
        drop(guard);
        drop(rx);
        assert_eq!(invoke(WM_KEYDOWN, key(0x5b, LLKHF_EXTENDED)), LRESULT(0));
        let r = capture.route.lock().report;
        assert_eq!(
            (capture.busy.load(Ordering::Relaxed), r.failed_send, r.win),
            (1, 1, 0)
        );
    }

    #[test]
    fn ctrl_alt_delete_does_not_forward_delete() {
        let (_capture, mut rx) = setup();
        for scan in [0x1d, 0x38] {
            assert_eq!(invoke(WM_KEYDOWN, key(scan, LLKHF_EXTENDED)), LRESULT(1));
            assert_eq!(
                rx.try_recv().unwrap().1,
                InputEvent::keyboard(scan as u16, true, true)
            );
        }
        for flags in [LLKHF_EXTENDED, KBDLLHOOKSTRUCT_FLAGS(0)] {
            for msg in [WM_KEYDOWN, WM_KEYUP] {
                assert_eq!(invoke(msg, key(0x53, flags)), LRESULT(0));
            }
        }
        assert!(rx.try_recv().is_err());
    }
}
