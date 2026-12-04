use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SetCursorPos, SM_CXSCREEN, SM_CYSCREEN,
};

use crate::error::InputError;
use core_protocol::{ButtonState, InputEvent, MouseButton};

/// Высокоточный инжектор пользовательского ввода в Windows с отслеживанием зажатых клавиш
pub struct WindowsInputInjector {
    origin_x: AtomicI32,
    origin_y: AtomicI32,
    screen_width: AtomicU32,
    screen_height: AtomicU32,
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
            origin_x: AtomicI32::new(0),
            origin_y: AtomicI32::new(0),
            screen_width: AtomicU32::new(if screen_width > 0 { screen_width } else { 1920 }),
            screen_height: AtomicU32::new(if screen_height > 0 {
                screen_height
            } else {
                1080
            }),
            pressed_keys: Mutex::new(HashSet::new()),
            pressed_mouse_buttons: Mutex::new(HashSet::new()),
        }
    }

    /// Создает инжектор с явно заданным разрешением целевого захвата
    pub fn with_dimensions(width: u32, height: u32) -> Self {
        Self {
            origin_x: AtomicI32::new(0),
            origin_y: AtomicI32::new(0),
            screen_width: AtomicU32::new(if width > 0 { width } else { 1920 }),
            screen_height: AtomicU32::new(if height > 0 { height } else { 1080 }),
            pressed_keys: Mutex::new(HashSet::new()),
            pressed_mouse_buttons: Mutex::new(HashSet::new()),
        }
    }

    /// Обновление целевых габаритов экрана при смене монитора или разрешения
    pub fn update_dimensions(&self, width: u32, height: u32) {
        if width > 0 {
            self.screen_width.store(width, Ordering::Relaxed);
        }
        if height > 0 {
            self.screen_height.store(height, Ordering::Relaxed);
        }
    }

    /// Обновление виртуальных координат и размеров активного монитора (для multi-monitor)
    pub fn update_region(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        self.origin_x.store(origin_x, Ordering::Relaxed);
        self.origin_y.store(origin_y, Ordering::Relaxed);
        self.update_dimensions(width, height);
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
                self.send(&[input])
            }

            InputEvent::MouseMoveAbsolute { x, y } => {
                let max_w = self.screen_width.load(Ordering::Relaxed).saturating_sub(1) as i32;
                let max_h = self.screen_height.load(Ordering::Relaxed).saturating_sub(1) as i32;
                let ox = self.origin_x.load(Ordering::Relaxed);
                let oy = self.origin_y.load(Ordering::Relaxed);
                let clamped_x = ox + (*x as i32).clamp(0, max_w);
                let clamped_y = oy + (*y as i32).clamp(0, max_h);
                // SAFETY: Прямая субпиксельная установка курсора через SetCursorPos в границах активного монитора
                unsafe {
                    let _ = SetCursorPos(clamped_x, clamped_y);
                }
                Ok(())
            }

            InputEvent::MouseButton { button, state } => {
                {
                    let mut held = self.pressed_mouse_buttons.lock();
                    if *state == ButtonState::Pressed {
                        held.insert(*button);
                    } else {
                        held.remove(button);
                    }
                }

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
                self.send(&[input])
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
                    self.send(&inputs[..count])?;
                }
                Ok(())
            }

            InputEvent::Keyboard {
                scan_code,
                is_extended,
                state,
            } => {
                let is_ctrl_alt_del = {
                    let mut held = self.pressed_keys.lock();
                    if *state == ButtonState::Pressed {
                        held.insert((*scan_code, *is_extended));
                    } else {
                        held.remove(&(*scan_code, *is_extended));
                    }
                    // Детектируем Ctrl + Alt + Del
                    let ctrl_held = held.contains(&(0x1D, false)) || held.contains(&(0x1D, true));
                    let alt_held = held.contains(&(0x38, false)) || held.contains(&(0x38, true));
                    *scan_code == 0x53 && ctrl_held && alt_held && *state == ButtonState::Pressed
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
                            dwExtraInfo: 0,
                        },
                    },
                };
                self.send(&[input])
            }

            InputEvent::Gamepad(_gamepad) => {
                // Геймпад обрабатывается через виртуальный XInput контроллер (ViGEmBus) при наличии драйвера.
                // В базовой поставке игнорируем без ошибки.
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
        // SAFETY: Динамическая загрузка sas.dll с гарантированным вызовом FreeLibrary
        unsafe {
            use windows::core::s;
            use windows::Win32::Foundation::FreeLibrary;
            use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
            let h_module = LoadLibraryA(s!("sas.dll"));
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
                        dwExtraInfo: 0,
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
                        dwExtraInfo: 0,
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
