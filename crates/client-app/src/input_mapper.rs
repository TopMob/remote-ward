use winit::keyboard::KeyCode;

/// Преобразование физической клавиши Winit в аппаратный Windows Scan Code (100% поддержка DirectInput/RawInput в играх)
pub fn keycode_to_scancode(key: KeyCode) -> Option<(u16, bool)> {
    match key {
        // Буквы QWERTY
        KeyCode::KeyA => Some((0x1E, false)),
        KeyCode::KeyB => Some((0x30, false)),
        KeyCode::KeyC => Some((0x2E, false)),
        KeyCode::KeyD => Some((0x20, false)),
        KeyCode::KeyE => Some((0x12, false)),
        KeyCode::KeyF => Some((0x21, false)),
        KeyCode::KeyG => Some((0x22, false)),
        KeyCode::KeyH => Some((0x23, false)),
        KeyCode::KeyI => Some((0x17, false)),
        KeyCode::KeyJ => Some((0x24, false)),
        KeyCode::KeyK => Some((0x25, false)),
        KeyCode::KeyL => Some((0x26, false)),
        KeyCode::KeyM => Some((0x32, false)),
        KeyCode::KeyN => Some((0x31, false)),
        KeyCode::KeyO => Some((0x18, false)),
        KeyCode::KeyP => Some((0x19, false)),
        KeyCode::KeyQ => Some((0x10, false)),
        KeyCode::KeyR => Some((0x13, false)),
        KeyCode::KeyS => Some((0x1F, false)),
        KeyCode::KeyT => Some((0x14, false)),
        KeyCode::KeyU => Some((0x16, false)),
        KeyCode::KeyV => Some((0x2F, false)),
        KeyCode::KeyW => Some((0x11, false)),
        KeyCode::KeyX => Some((0x2D, false)),
        KeyCode::KeyY => Some((0x15, false)),
        KeyCode::KeyZ => Some((0x2C, false)),

        // Цифры основного ряда
        KeyCode::Digit0 => Some((0x0B, false)),
        KeyCode::Digit1 => Some((0x02, false)),
        KeyCode::Digit2 => Some((0x03, false)),
        KeyCode::Digit3 => Some((0x04, false)),
        KeyCode::Digit4 => Some((0x05, false)),
        KeyCode::Digit5 => Some((0x06, false)),
        KeyCode::Digit6 => Some((0x07, false)),
        KeyCode::Digit7 => Some((0x08, false)),
        KeyCode::Digit8 => Some((0x09, false)),
        KeyCode::Digit9 => Some((0x0A, false)),

        // Служебные и игровые клавиши
        KeyCode::Escape => Some((0x01, false)),
        KeyCode::Space => Some((0x39, false)),
        KeyCode::Enter => Some((0x1C, false)),
        KeyCode::Tab => Some((0x0F, false)),
        KeyCode::Backspace => Some((0x0E, false)),
        KeyCode::ShiftLeft => Some((0x2A, false)),
        KeyCode::ShiftRight => Some((0x36, false)),
        KeyCode::ControlLeft => Some((0x1D, false)),
        KeyCode::ControlRight => Some((0x1D, true)), // Extended
        KeyCode::AltLeft => Some((0x38, false)),
        KeyCode::AltRight => Some((0x38, true)), // Extended
        KeyCode::CapsLock => Some((0x3A, false)),

        // Стрелки (Extended)
        KeyCode::ArrowUp => Some((0x48, true)),
        KeyCode::ArrowDown => Some((0x50, true)),
        KeyCode::ArrowLeft => Some((0x4B, true)),
        KeyCode::ArrowRight => Some((0x4D, true)),

        // Навигация (Extended)
        KeyCode::Insert => Some((0x52, true)),
        KeyCode::Delete => Some((0x53, true)),
        KeyCode::Home => Some((0x47, true)),
        KeyCode::End => Some((0x4F, true)),
        KeyCode::PageUp => Some((0x49, true)),
        KeyCode::PageDown => Some((0x51, true)),

        // Функциональные клавиши F1-F12
        KeyCode::F1 => Some((0x3B, false)),
        KeyCode::F2 => Some((0x3C, false)),
        KeyCode::F3 => Some((0x3D, false)),
        KeyCode::F4 => Some((0x3E, false)),
        KeyCode::F5 => Some((0x3F, false)),
        KeyCode::F6 => Some((0x40, false)),
        KeyCode::F7 => Some((0x41, false)),
        KeyCode::F8 => Some((0x42, false)),
        KeyCode::F9 => Some((0x43, false)),
        KeyCode::F10 => Some((0x44, false)),
        KeyCode::F11 => Some((0x57, false)),
        KeyCode::F12 => Some((0x58, false)),
        KeyCode::F13 => Some((0x64, false)),
        KeyCode::F14 => Some((0x65, false)),
        KeyCode::F15 => Some((0x66, false)),
        KeyCode::F16 => Some((0x67, false)),
        KeyCode::F17 => Some((0x68, false)),
        KeyCode::F18 => Some((0x69, false)),
        KeyCode::F19 => Some((0x6A, false)),
        KeyCode::F20 => Some((0x6B, false)),
        KeyCode::F21 => Some((0x6C, false)),
        KeyCode::F22 => Some((0x6D, false)),
        KeyCode::F23 => Some((0x6E, false)),
        KeyCode::F24 => Some((0x76, false)),

        // Знаки препинания и русские буквы (б, ю, ., э, ж, х, ъ, ё, -, =)
        KeyCode::Minus => Some((0x0C, false)),
        KeyCode::Equal => Some((0x0D, false)),
        KeyCode::BracketLeft => Some((0x1A, false)), // х
        KeyCode::BracketRight => Some((0x1B, false)), // ъ
        KeyCode::Semicolon => Some((0x27, false)),   // ж
        KeyCode::Quote => Some((0x28, false)),       // э
        KeyCode::Backquote => Some((0x29, false)),   // ё
        KeyCode::Backslash => Some((0x2B, false)),
        KeyCode::IntlBackslash => Some((0x56, false)),
        KeyCode::Comma => Some((0x33, false)),  // б
        KeyCode::Period => Some((0x34, false)), // ю
        KeyCode::Slash => Some((0x35, false)),  // . / ?

        // Windows клавиши и системные
        KeyCode::SuperLeft => Some((0x5B, true)),
        KeyCode::SuperRight => Some((0x5C, true)),
        KeyCode::ContextMenu => Some((0x5D, true)),
        KeyCode::PrintScreen => Some((0x37, true)),
        KeyCode::ScrollLock => Some((0x46, false)),
        KeyCode::Pause => Some((0x45, false)),

        // Numpad
        KeyCode::NumLock => Some((0x45, true)),
        KeyCode::Numpad0 => Some((0x52, false)),
        KeyCode::Numpad1 => Some((0x4F, false)),
        KeyCode::Numpad2 => Some((0x50, false)),
        KeyCode::Numpad3 => Some((0x51, false)),
        KeyCode::Numpad4 => Some((0x4B, false)),
        KeyCode::Numpad5 => Some((0x4C, false)),
        KeyCode::Numpad6 => Some((0x4D, false)),
        KeyCode::Numpad7 => Some((0x47, false)),
        KeyCode::Numpad8 => Some((0x48, false)),
        KeyCode::Numpad9 => Some((0x49, false)),
        KeyCode::NumpadDecimal => Some((0x53, false)),
        KeyCode::NumpadDivide => Some((0x35, true)),
        KeyCode::NumpadMultiply => Some((0x37, false)),
        KeyCode::NumpadSubtract => Some((0x4A, false)),
        KeyCode::NumpadAdd => Some((0x4E, false)),
        KeyCode::NumpadEnter => Some((0x1C, true)),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wasd_gaming_scancodes() {
        assert_eq!(keycode_to_scancode(KeyCode::KeyW), Some((0x11, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyA), Some((0x1E, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyS), Some((0x1F, false)));
        assert_eq!(keycode_to_scancode(KeyCode::KeyD), Some((0x20, false)));
        assert_eq!(keycode_to_scancode(KeyCode::Space), Some((0x39, false)));
        assert_eq!(keycode_to_scancode(KeyCode::ShiftLeft), Some((0x2A, false)));
        assert_eq!(
            keycode_to_scancode(KeyCode::ControlLeft),
            Some((0x1D, false))
        );
    }

    #[test]
    fn test_extended_keys() {
        // Стрелки должны иметь флаг is_extended = true
        assert_eq!(keycode_to_scancode(KeyCode::ArrowUp), Some((0x48, true)));
        assert_eq!(keycode_to_scancode(KeyCode::ArrowDown), Some((0x50, true)));
        assert_eq!(keycode_to_scancode(KeyCode::ArrowLeft), Some((0x4B, true)));
        assert_eq!(keycode_to_scancode(KeyCode::ArrowRight), Some((0x4D, true)));
        assert_eq!(keycode_to_scancode(KeyCode::SuperLeft), Some((0x5B, true)));
    }

    #[test]
    fn test_function_keys() {
        assert_eq!(keycode_to_scancode(KeyCode::F1), Some((0x3B, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F5), Some((0x3F, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F8), Some((0x42, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F10), Some((0x44, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F11), Some((0x57, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F12), Some((0x58, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F13), Some((0x64, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F23), Some((0x6E, false)));
        assert_eq!(keycode_to_scancode(KeyCode::F24), Some((0x76, false)));
    }

    #[test]
    fn pause_and_numlock_and_extra_keys_map_distinct_scancodes() {
        assert_eq!(keycode_to_scancode(KeyCode::Pause), Some((0x45, false)));
        assert_eq!(keycode_to_scancode(KeyCode::NumLock), Some((0x45, true)));
        assert_ne!(
            keycode_to_scancode(KeyCode::Pause),
            keycode_to_scancode(KeyCode::NumLock)
        );
        assert_eq!(
            keycode_to_scancode(KeyCode::ScrollLock),
            Some((0x46, false))
        );
        assert_eq!(
            keycode_to_scancode(KeyCode::IntlBackslash),
            Some((0x56, false))
        );
        let all = [
            KeyCode::Pause,
            KeyCode::NumLock,
            KeyCode::ScrollLock,
            KeyCode::IntlBackslash,
            KeyCode::F12,
            KeyCode::F13,
            KeyCode::F14,
            KeyCode::F15,
            KeyCode::F16,
            KeyCode::F17,
            KeyCode::F18,
            KeyCode::F19,
            KeyCode::F20,
            KeyCode::F21,
            KeyCode::F22,
            KeyCode::F23,
            KeyCode::F24,
        ];
        let mut seen = std::collections::HashSet::new();
        for key in all {
            let mapped = keycode_to_scancode(key).unwrap();
            assert!(mapped.0 <= 255);
            assert!(seen.insert(mapped), "duplicate scancode for {key:?}");
        }
    }
}
