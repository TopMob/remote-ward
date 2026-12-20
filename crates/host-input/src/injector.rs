use parking_lot::{Mutex, RwLock};
use std::collections::HashSet;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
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
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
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

    fn inject_with_sender<F>(&self, event: &InputEvent, mut send_fn: F) -> Result<(), InputError>
    where
        F: FnMut(&[INPUT]) -> Result<(), InputError>,
    {
        match event {
            InputEvent::Snapshot(desired) => {
                let mut held = core_protocol::HeldInput::default();
                for &(scan, ext) in self.pressed_keys.lock().iter() {
                    held.apply(&InputEvent::keyboard(scan, true, ext));
                }
                for &button in self.pressed_mouse_buttons.lock().iter() {
                    held.apply(&InputEvent::MouseButton {
                        button,
                        state: ButtonState::Pressed,
                    });
                }
                let sender: &mut dyn FnMut(&[INPUT]) -> Result<(), InputError> = &mut send_fn;
                let mut result = Ok(());
                held.changes(desired, |event| {
                    if let Err(error) = self.inject_with_sender(&event, &mut *sender) {
                        result = Err(error);
                    }
                });
                result
            }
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
                let axis = |v: i32, origin: i32, size: i32| {
                    let span = i64::from(size).max(1);
                    (((i64::from(v) - i64::from(origin)) * 65536 + 32768) / span).clamp(0, 65535)
                        as i32
                };
                let (dx, dy) = unsafe {
                    (
                        axis(
                            clamped_x,
                            GetSystemMetrics(SM_XVIRTUALSCREEN),
                            GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        ),
                        axis(
                            clamped_y,
                            GetSystemMetrics(SM_YVIRTUALSCREEN),
                            GetSystemMetrics(SM_CYVIRTUALSCREEN),
                        ),
                    )
                };
                send_fn(&[INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            ..Default::default()
                        },
                    },
                }])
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
                is_down,
            } => {
                validate_scancode(*scan_code)?;

                if *is_down {
                    let held = self.pressed_keys.lock();
                    if !held.contains(&(*scan_code, *is_extended)) && held.len() >= MAX_PRESSED_KEYS
                    {
                        return Err(InputError::InvalidParameters(format!(
                            "Превышен лимит одновременно зажатых клавиш ({MAX_PRESSED_KEYS})"
                        )));
                    }
                }

                if *scan_code == 0x53 && *is_extended && *is_down {
                    let held = self.pressed_keys.lock();
                    let ctrl = held.contains(&(0x1D, false)) || held.contains(&(0x1D, true));
                    let alt = held.contains(&(0x38, false)) || held.contains(&(0x38, true));
                    if ctrl && alt {
                        return Err(InputError::InvalidParameters("Ctrl+Alt+Del".into()));
                    }
                }

                let mut flags = KEYEVENTF_SCANCODE;
                if *is_extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !*is_down {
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
                if *is_down {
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
        // SAFETY: the initialized INPUT slice stays live for this synchronous call.
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent != inputs.len() as u32 {
            // SAFETY: read the calling thread error immediately after SendInput.
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            return Err(InputError::SendInputFailed {
                sent,
                expected: inputs.len() as u32,
                error_code: err.0,
            });
        }
        Ok(())
    }

    /// Гарантированный сброс всех зажатых клавиш и кнопок мыши при обрыве соединения или завершении сессии
    pub fn release_all(&self) {
        self.release_with(|inputs| self.send(inputs));
    }
    fn release_with(&self, send: impl Fn(&[INPUT]) -> Result<(), InputError>) {
        let keys = self.pressed_keys();
        let buttons = self.pressed_mouse_buttons();
        for button in buttons {
            let _ = self.inject_with_sender(
                &InputEvent::MouseButton {
                    button,
                    state: ButtonState::Released,
                },
                &send,
            );
        }
        for (scan_code, is_extended) in keys {
            let _ = self.inject_with_sender(
                &InputEvent::Keyboard {
                    scan_code,
                    is_extended,
                    is_down: false,
                },
                &send,
            );
        }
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
    fn physical_keyboard_flags_survive_transport() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        for (scan, extended) in [(0x5b, true), (0x20, false), (0x38, false), (0x0f, false)] {
            for down in [true, false] {
                let packet = core_protocol::InputPacket::new(
                    7,
                    1,
                    InputEvent::keyboard(scan, down, extended),
                );
                let mut buf = [0; 96];
                let len = packet.write_to_slice(&mut buf).unwrap();
                let decoded = core_protocol::InputPacket::from_packet(&buf[..len]).unwrap();
                injector
                    .inject_with_sender(&decoded.event, |inputs| {
                        assert_eq!(inputs[0].r#type, INPUT_KEYBOARD);
                        // SAFETY: the INPUT_KEYBOARD discriminant selects the initialized ki member.
                        let ki = unsafe { inputs[0].Anonymous.ki };
                        assert_eq!(ki.wVk, VIRTUAL_KEY(0));
                        assert_eq!(ki.wScan, scan);
                        assert!(ki.dwFlags.contains(KEYEVENTF_SCANCODE));
                        assert_eq!(ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY), extended);
                        assert_eq!(ki.dwFlags.contains(KEYEVENTF_KEYUP), !down);
                        Ok(())
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn snapshot_only_sends_differences() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        let mut held = core_protocol::HeldInput::default();
        held.apply(&InputEvent::keyboard(29, true, true));
        held.apply(&InputEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        });
        let mut sent = 0;
        for state in [held.clone(), held, Default::default()] {
            injector
                .inject_with_sender(&InputEvent::Snapshot(state), |_| {
                    sent += 1;
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(sent, 4);
        assert!(injector.pressed_keys().is_empty() && injector.pressed_mouse_buttons().is_empty());
    }

    #[test]
    fn release_retries_only_tracked_inputs() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        injector
            .inject_with_sender(
                &InputEvent::Keyboard {
                    scan_code: 30,
                    is_extended: false,
                    is_down: true,
                },
                ok_send,
            )
            .unwrap();
        injector.release_with(fail_send);
        assert!(injector.is_key_pressed(30, false));
        injector.release_with(ok_send);
        injector.release_with(|_| panic!("redundant release"));
    }
    #[test]
    fn test_failed_send_does_not_mutate_pressed_tracking() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        let key_press = InputEvent::Keyboard {
            scan_code: 0x11,
            is_extended: false,
            is_down: true,
        };
        let key_release = InputEvent::Keyboard {
            scan_code: 0x11,
            is_extended: false,
            is_down: false,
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
                is_down: true,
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
                is_down: true,
            };
            assert!(injector.inject_with_sender(&ev, ok_send).is_ok());
        }
        assert_eq!(injector.pressed_keys().len(), MAX_PRESSED_KEYS);

        // 65-я уникальная клавиша должна быть отклонена.
        let overflow_ev = InputEvent::Keyboard {
            scan_code: (MAX_PRESSED_KEYS as u16) + 1,
            is_extended: false,
            is_down: true,
        };
        assert!(matches!(
            injector.inject_with_sender(&overflow_ev, ok_send),
            Err(InputError::InvalidParameters(_))
        ));
        assert_eq!(injector.pressed_keys().len(), MAX_PRESSED_KEYS);
        injector.release_with(ok_send);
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
