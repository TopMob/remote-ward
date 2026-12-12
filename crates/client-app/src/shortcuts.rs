use crate::input_mapper::keycode_to_scancode;
use core_protocol::{ButtonState, InputEvent};
use std::cell::RefCell;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use winit::keyboard::KeyCode;

struct Route {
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

pub(super) struct ShortcutHook(HHOOK);

impl ShortcutHook {
    pub(super) fn install(
        window: HWND,
        tx: UnboundedSender<InputEvent>,
    ) -> windows::core::Result<Self> {
        // SAFETY: null name selects the running executable, loaded throughout the hook lifetime.
        let module = unsafe { GetModuleHandleW(None) }?;
        // SAFETY: static callback runs on this winit message-loop thread. Drop removes the hook here.
        let handle = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(callback), module, 0) }?;
        ROUTE.set(Some(Route {
            window,
            tx,
            down: [false; KEYS.len()],
        }));
        Ok(Self(handle))
    }
}

impl Drop for ShortcutHook {
    fn drop(&mut self) {
        if let Some(mut route) = ROUTE.take() {
            route.release()
        }
        // SAFETY: unique handle from install, removed exactly once on the installing thread.
        if let Err(e) = unsafe { UnhookWindowsHookEx(self.0) } {
            tracing::error!("UnhookWindowsHookEx: {e}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shortcut_order_and_hud_release() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut route = Route {
            window: HWND::default(),
            tx,
            down: [false; KEYS.len()],
        };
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
        assert!(rx.try_recv().is_err());
    }
}
