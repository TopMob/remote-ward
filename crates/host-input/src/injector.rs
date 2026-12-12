use parking_lot::{Mutex, RwLock};
use std::collections::HashSet;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};

/// Local Win32 event marker only. Never serialized or used for authentication.
pub const REMOTE_WARD_KEYBOARD_TAG: usize = usize::from_le_bytes(*b"RWKey001");

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
const MAX_PRESSED_KEYS: usize = 64;

fn validate_scancode(scan_code: u16) -> Result<(), InputError> {
    if scan_code == 0 || scan_code > 0xFF || scan_code == 0xE0 || scan_code == 0xE1 {
        return Err(InputError::InvalidParameters(format!(
            "Недопустимый скан-код клавиатуры: {scan_code:#06x}"
        )));
    }
    Ok(())
}
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SetCursorPos, SM_CXSCREEN, SM_CYSCREEN,
};

use crate::error::InputError;
use core_protocol::{ButtonState, InputEvent, MouseButton};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MonitorGeometry {
    offset_x: i32,
    offset_y: i32,
    width: u32,
    height: u32,
}

#[inline]
fn clamp_absolute_cursor(geom: MonitorGeometry, x: u32, y: u32) -> (i32, i32) {
    let max_x = geom.width.saturating_sub(1).min(i32::MAX as u32);
    let max_y = geom.height.saturating_sub(1).min(i32::MAX as u32);
    let local_x = x.min(max_x) as i32;
    let local_y = y.min(max_y) as i32;
    (
        geom.offset_x.saturating_add(local_x),
        geom.offset_y.saturating_add(local_y),
    )
}

/// Высокоточный инжектор пользовательского ввода в Windows с отслеживанием зажатых клавиш
pub struct WindowsInputInjector {
    geometry: RwLock<MonitorGeometry>,
    pressed_keys: Mutex<HashSet<(u16, bool)>>,
    pressed_mouse_buttons: Mutex<HashSet<MouseButton>>,
}

impl WindowsInputInjector {
    /// Создает инжектор с автоматическим определением разрешения основного экрана
    pub fn new() -> Self {
        // SAFETY: GetSystemMetrics с константами SM_CXSCREEN/SM_CYSCREEN безопасен.
        let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) } as u32;
        let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) } as u32;

        Self {
            geometry: RwLock::new(MonitorGeometry {
                offset_x: 0,
                offset_y: 0,
                width: if screen_width > 0 { screen_width } else { 1920 },
                height: if screen_height > 0 {
                    screen_height
                } else {
                    1080
                },
            }),
            pressed_keys: Mutex::new(HashSet::new()),
            pressed_mouse_buttons: Mutex::new(HashSet::new()),
        }
    }

    /// Создает инжектор с явно заданным разрешением целевого захвата
    pub fn with_dimensions(width: u32, height: u32) -> Self {
        Self {
            geometry: RwLock::new(MonitorGeometry {
                offset_x: 0,
                offset_y: 0,
                width: if width > 0 { width } else { 1920 },
                height: if height > 0 { height } else { 1080 },
            }),
            pressed_keys: Mutex::new(HashSet::new()),
            pressed_mouse_buttons: Mutex::new(HashSet::new()),
        }
    }

    /// Обновление целевых габаритов экрана при смене монитора или разрешения
    pub fn update_dimensions(&self, width: u32, height: u32) {
        let mut geom = self.geometry.write();
        if width > 0 {
            geom.width = width;
        }
        if height > 0 {
            geom.height = height;
        }
    }

    /// Обновление виртуальных координат и размеров активного монитора (для multi-monitor)
    pub fn update_region(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        let mut geom = self.geometry.write();
        geom.offset_x = origin_x;
        geom.offset_y = origin_y;
        if width > 0 {
            geom.width = width;
        }
        if height > 0 {
            geom.height = height;
        }
    }

    /// Атомарный снимок текущей геометрии активного монитора `(offset_x, offset_y, width, height)`.
    pub fn region_snapshot(&self) -> (i32, i32, u32, u32) {
        let geom = *self.geometry.read();
        (geom.offset_x, geom.offset_y, geom.width, geom.height)
    }

    /// Возвращает текущее множество зажатых скан-кодов клавиш (для тестирования и верификации)
    pub fn pressed_keys(&self) -> HashSet<(u16, bool)> {
        self.pressed_keys.lock().clone()
    }

    /// Возвращает текущее множество зажатых кнопок мыши (для тестирования и верификации)
    pub fn pressed_mouse_buttons(&self) -> HashSet<MouseButton> {
        self.pressed_mouse_buttons.lock().clone()
    }

    /// Проверяет, зажата ли конкретная клавиша
    pub fn is_key_pressed(&self, scan_code: u16, is_extended: bool) -> bool {
        self.pressed_keys.lock().contains(&(scan_code, is_extended))
    }

    /// Проверяет, зажата ли конкретная кнопка мыши
    pub fn is_mouse_button_pressed(&self, button: MouseButton) -> bool {
        self.pressed_mouse_buttons.lock().contains(&button)
    }

    /// Инжекция одного события ввода в ОС
    pub fn inject(&self, event: &InputEvent) -> Result<(), InputError> {
        self.inject_with_sender(event, |inputs| self.send(inputs))
    }

    fn inject_with_sender<F>(&self, event: &InputEvent, send_fn: F) -> Result<(), InputError>
    where
        F: FnOnce(&[INPUT]) -> Result<(), InputError>,
    {
        match event {
            InputEvent::MouseMoveRelative { dx, dy } => {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: *dx,
                            dy: *dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                send_fn(&[input])
            }

            InputEvent::MouseMoveAbsolute { x, y } => {
                let geom = *self.geometry.read();
                let (clamped_x, clamped_y) = clamp_absolute_cursor(geom, *x, *y);
                // SAFETY: `clamped_x`/`clamped_y` вычислены в границах активного монитора,
                // вызов Win32 `SetCursorPos` безопасен для любых `i32` координат.
                if let Err(err) = unsafe { SetCursorPos(clamped_x, clamped_y) } {
                    tracing::warn!(
                        "Ошибка SetCursorPos({}, {}): {:?}",
                        clamped_x,
                        clamped_y,
                        err
                    );
                    return Err(InputError::SendInputFailed {
                        sent: 0,
                        expected: 1,
                        error_code: err.code().0 as u32,
                    });
                }
                Ok(())
            }

            InputEvent::MouseButton { button, state } => {
                let (flags, mouse_data) = match button {
                    MouseButton::Left => (
                        if *state == ButtonState::Pressed {
                            MOUSEEVENTF_LEFTDOWN
                        } else {
                            MOUSEEVENTF_LEFTUP
                        },
                        0,
                    ),
                    MouseButton::Right => (
                        if *state == ButtonState::Pressed {
                            MOUSEEVENTF_RIGHTDOWN
                        } else {
                            MOUSEEVENTF_RIGHTUP
                        },
                        0,
                    ),
                    MouseButton::Middle => (
                        if *state == ButtonState::Pressed {
                            MOUSEEVENTF_MIDDLEDOWN
                        } else {
                            MOUSEEVENTF_MIDDLEUP
                        },
                        0,
                    ),
                    MouseButton::X1 => (
                        if *state == ButtonState::Pressed {
                            MOUSEEVENTF_XDOWN
                        } else {
                            MOUSEEVENTF_XUP
                        },
                        XBUTTON1,
                    ),
                    MouseButton::X2 => (
                        if *state == ButtonState::Pressed {
                            MOUSEEVENTF_XDOWN
                        } else {
                            MOUSEEVENTF_XUP
                        },
                        XBUTTON2,
                    ),
                };

                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: mouse_data,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                send_fn(&[input])?;

                // Обновляем состояние зажатых кнопок только после успешного SendInput
                let mut held = self.pressed_mouse_buttons.lock();
                if *state == ButtonState::Pressed {
                    held.insert(*button);
                } else {
                    held.remove(button);
                }
                Ok(())
            }

            InputEvent::MouseWheel { delta_y, delta_x } => {
                let mut inputs = [INPUT::default(); 2];
                let mut count = 0;

                if *delta_y != 0 {
                    inputs[count] = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: *delta_y as u32,
                                dwFlags: MOUSEEVENTF_WHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }

                if *delta_x != 0 {
                    inputs[count] = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: *delta_x as u32,
                                dwFlags: MOUSEEVENTF_HWHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }

                if count > 0 {
                    send_fn(&inputs[..count])?;
                }
                Ok(())
            }

            InputEvent::Keyboard {
                scan_code,
                is_extended,
                state,
            } => {
                validate_scancode(*scan_code)?;

                if *state == ButtonState::Pressed {
                    let held = self.pressed_keys.lock();
                    if !held.contains(&(*scan_code, *is_extended)) && held.len() >= MAX_PRESSED_KEYS
                    {
                        return Err(InputError::InvalidParameters(format!(
                            "Превышен лимит одновременно зажатых клавиш ({MAX_PRESSED_KEYS})"
                        )));
                    }
                }

                let is_ctrl_alt_del = if *scan_code == 0x53 && *state == ButtonState::Pressed {
                    let held = self.pressed_keys.lock();
                    let ctrl_held = held.contains(&(0x1D, false)) || held.contains(&(0x1D, true));
                    let alt_held = held.contains(&(0x38, false)) || held.contains(&(0x38, true));
                    ctrl_held && alt_held
                } else {
                    false
                };

                if is_ctrl_alt_del {
                    tracing::info!("[ИНЖЕКТОР] Обнаружена комбинация Ctrl+Alt+Del -> вызов Secure Attention Sequence (SAS)");
                    self.send_sas();
                }

                let mut flags = KEYEVENTF_SCANCODE;
                if *is_extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if *state == ButtonState::Released {
                    flags |= KEYEVENTF_KEYUP;
                }

                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: *scan_code,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: REMOTE_WARD_KEYBOARD_TAG,
                        },
                    },
                };
                send_fn(&[input])?;

                // Обновляем pressed_keys только после успешного SendInput,
                // чтобы сбой отпускания не сбрасывал отслеживание зажатой клавиши.
                let mut held = self.pressed_keys.lock();
                if *state == ButtonState::Pressed {
                    if held.len() < MAX_PRESSED_KEYS {
                        held.insert((*scan_code, *is_extended));
                    }
                } else {
                    held.remove(&(*scan_code, *is_extended));
                }
                Ok(())
            }
        }
    }

    fn send(&self, inputs: &[INPUT]) -> Result<(), InputError> {
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent != inputs.len() as u32 {
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            return Err(InputError::SendInputFailed {
                sent,
                expected: inputs.len() as u32,
                error_code: err.0,
            });
        }
        Ok(())
    }

    /// Отправка Secure Attention Sequence (Ctrl+Alt+Del) в Windows через sas.dll
    pub fn send_sas(&self) -> bool {
        // SAFETY: Загружаем sas.dll строго из System32 (`LOAD_LIBRARY_SEARCH_SYSTEM32`)
        // для защиты от DLL planting (CWE-427), с гарантированным вызовом FreeLibrary.
        unsafe {
            use windows::core::s;
            use windows::Win32::Foundation::FreeLibrary;
            use windows::Win32::System::LibraryLoader::{
                GetProcAddress, LoadLibraryExA, LOAD_LIBRARY_SEARCH_SYSTEM32,
            };
            let h_module = LoadLibraryExA(s!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32);
            if let Ok(module) = h_module {
                if !module.is_invalid() {
                    let mut success = false;
                    let proc = GetProcAddress(module, s!("SendSAS"));
                    if let Some(proc) = proc {
                        type SendSasFn = unsafe extern "system" fn(i32);
                        // SAFETY: Сигнатура `SendSAS(BOOL AsUser)` из системной `sas.dll` принимает i32.
                        let send_sas_fn: SendSasFn = std::mem::transmute(proc);
                        send_sas_fn(0); // 0 = FALSE (system SAS)
                        tracing::info!("Успешно вызван SendSAS (Secure Attention Sequence)");
                        success = true;
                    }
                    let _ = FreeLibrary(module);
                    return success;
                }
            }
            tracing::debug!("sas.dll SendSAS недоступен, используется стандартный ввод");
            false
        }
    }

    /// Гарантированный сброс всех зажатых клавиш и кнопок мыши при обрыве соединения или завершении сессии
    pub fn release_all(&self) {
        let mut inputs = Vec::new();

        // 1. Отпускаем все зажатые кнопки мыши
        let held_buttons: Vec<MouseButton> = {
            let mut guard = self.pressed_mouse_buttons.lock();
            guard.drain().collect()
        };

        for button in held_buttons {
            let (flag, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::X1 => (MOUSEEVENTF_XUP, XBUTTON1),
                MouseButton::X2 => (MOUSEEVENTF_XUP, XBUTTON2),
            };
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: data,
                        dwFlags: flag,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }

        // Страховочный сброс базовых кнопок мыши
        for flag in [
            MOUSEEVENTF_LEFTUP,
            MOUSEEVENTF_RIGHTUP,
            MOUSEEVENTF_MIDDLEUP,
        ] {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: flag,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }

        // 2. Отпускаем все реально зажатые клавиши
        let held_keys: Vec<(u16, bool)> = {
            let mut guard = self.pressed_keys.lock();
            guard.drain().collect()
        };

        for (scan_code, is_extended) in held_keys {
            let mut dw_flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
            if is_extended {
                dw_flags |= KEYEVENTF_EXTENDEDKEY;
            }
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: scan_code,
                        dwFlags: dw_flags,
                        time: 0,
                        dwExtraInfo: REMOTE_WARD_KEYBOARD_TAG,
                    },
                },
            });
        }

        // Страховочный сброс системных модификаторов: LCtrl, RCtrl, LAlt, RAlt, LShift, RShift, LWin, RWin
        let modifier_scancodes = [
            (0x1D, false),
            (0x1D, true),
            (0x38, false),
            (0x38, true),
            (0x2A, false),
            (0x36, false),
            (0x5B, true),
            (0x5C, true),
        ];

        for (sc, is_ext) in modifier_scancodes {
            let mut dw_flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
            if is_ext {
                dw_flags |= KEYEVENTF_EXTENDEDKEY;
            }
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: sc,
                        dwFlags: dw_flags,
                        time: 0,
                        dwExtraInfo: REMOTE_WARD_KEYBOARD_TAG,
                    },
                },
            });
        }

        let _ = self.send(&inputs);
    }
}

impl Default for WindowsInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        // Гарантированный сброс всех зажатых клавиш и кнопок мыши при завершении работы инжектора
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail_send(_inputs: &[INPUT]) -> Result<(), InputError> {
        Err(InputError::SendInputFailed {
            sent: 0,
            expected: 1,
            error_code: 5,
        })
    }

    fn ok_send(_inputs: &[INPUT]) -> Result<(), InputError> {
        Ok(())
    }

    #[test]
    fn test_failed_send_does_not_mutate_pressed_tracking() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        let key_press = InputEvent::Keyboard {
            scan_code: 0x11,
            is_extended: false,
            state: ButtonState::Pressed,
        };
        let key_release = InputEvent::Keyboard {
            scan_code: 0x11,
            is_extended: false,
            state: ButtonState::Released,
        };
        let mouse_press = InputEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        };
        let mouse_release = InputEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Released,
        };

        // Сбой SendInput при нажатии не должен добавлять клавишу/кнопку в tracked sets.
        assert!(injector.inject_with_sender(&key_press, fail_send).is_err());
        assert!(!injector.is_key_pressed(0x11, false));
        assert!(injector
            .inject_with_sender(&mouse_press, fail_send)
            .is_err());
        assert!(!injector.is_mouse_button_pressed(MouseButton::Left));

        // Успешное нажатие добавляет в tracked sets.
        assert!(injector.inject_with_sender(&key_press, ok_send).is_ok());
        assert!(injector.is_key_pressed(0x11, false));
        assert!(injector.inject_with_sender(&mouse_press, ok_send).is_ok());
        assert!(injector.is_mouse_button_pressed(MouseButton::Left));

        // Сбой SendInput при отпускании НЕ должен удалять из tracked sets.
        assert!(injector
            .inject_with_sender(&key_release, fail_send)
            .is_err());
        assert!(injector.is_key_pressed(0x11, false));
        assert!(injector
            .inject_with_sender(&mouse_release, fail_send)
            .is_err());
        assert!(injector.is_mouse_button_pressed(MouseButton::Left));

        // Успешное отпускание удаляет из tracked sets.
        assert!(injector.inject_with_sender(&key_release, ok_send).is_ok());
        assert!(!injector.is_key_pressed(0x11, false));
        assert!(injector.inject_with_sender(&mouse_release, ok_send).is_ok());
        assert!(!injector.is_mouse_button_pressed(MouseButton::Left));
    }

    #[test]
    fn test_scancode_validation_and_pressed_keys_cap() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        for bad_sc in [0u16, 0xE0, 0xE1, 0x100, 0xFFFF] {
            let ev = InputEvent::Keyboard {
                scan_code: bad_sc,
                is_extended: false,
                state: ButtonState::Pressed,
            };
            assert!(
                matches!(
                    injector.inject_with_sender(&ev, ok_send),
                    Err(InputError::InvalidParameters(_))
                ),
                "scancode {bad_sc:#x} must be rejected"
            );
        }
        assert!(injector.pressed_keys().is_empty());

        for sc in 1u16..=MAX_PRESSED_KEYS as u16 {
            let ev = InputEvent::Keyboard {
                scan_code: sc,
                is_extended: false,
                state: ButtonState::Pressed,
            };
            assert!(injector.inject_with_sender(&ev, ok_send).is_ok());
        }
        assert_eq!(injector.pressed_keys().len(), MAX_PRESSED_KEYS);

        // 65-я уникальная клавиша должна быть отклонена.
        let overflow_ev = InputEvent::Keyboard {
            scan_code: (MAX_PRESSED_KEYS as u16) + 1,
            is_extended: false,
            state: ButtonState::Pressed,
        };
        assert!(matches!(
            injector.inject_with_sender(&overflow_ev, ok_send),
            Err(InputError::InvalidParameters(_))
        ));
        assert_eq!(injector.pressed_keys().len(), MAX_PRESSED_KEYS);
    }

    #[test]
    fn test_clamp_absolute_cursor_u32_overflow_and_negative_origin() {
        let primary = MonitorGeometry {
            offset_x: 0,
            offset_y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(clamp_absolute_cursor(primary, 0, 0), (0, 0));
        assert_eq!(
            clamp_absolute_cursor(primary, u32::MAX, u32::MAX),
            (1919, 1079)
        );

        let left_monitor = MonitorGeometry {
            offset_x: -2560,
            offset_y: 120,
            width: 2560,
            height: 1440,
        };
        assert_eq!(clamp_absolute_cursor(left_monitor, 0, 0), (-2560, 120));
        assert_eq!(
            clamp_absolute_cursor(left_monitor, u32::MAX, 5000),
            (-1, 1559)
        );

        let huge_width = MonitorGeometry {
            offset_x: i32::MAX - 10,
            offset_y: 0,
            width: u32::MAX,
            height: 1,
        };
        assert_eq!(
            clamp_absolute_cursor(huge_width, u32::MAX, 99),
            (i32::MAX, 0)
        );
    }

    #[test]
    fn test_monitor_geometry_snapshot_is_consistent() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        assert_eq!(injector.region_snapshot(), (0, 0, 1920, 1080));
        injector.update_region(-1920, 0, 1920, 1200);
        assert_eq!(injector.region_snapshot(), (-1920, 0, 1920, 1200));
        injector.update_dimensions(2560, 1440);
        assert_eq!(injector.region_snapshot(), (-1920, 0, 2560, 1440));
    }
}
