use bincode::Options;
use serde::{Deserialize, Serialize};

/// Максимально допустимый размер датаграммы ввода для защиты от OOM
pub const MAX_INPUT_PACKET_SIZE: u64 = 4096;

/// Bitmask of valid `MouseButton` positions in `HeldInput::buttons` (bits 1..=5).
pub const VALID_BUTTONS_MASK: u8 = (1 << MouseButton::Left as u8)
    | (1 << MouseButton::Right as u8)
    | (1 << MouseButton::Middle as u8)
    | (1 << MouseButton::X1 as u8)
    | (1 << MouseButton::X2 as u8);

/// Maximum number of simultaneously held keys accepted from a single input snapshot.
pub const MAX_SNAPSHOT_HELD_KEYS: usize = 32;

/// На wire-уровне bincode 1.3 кодирует enum как `u32`; `repr(u8)` задаёт битовые позиции для `HeldInput`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 1,
    Right = 2,
    Middle = 3,
    X1 = 4,
    X2 = 5,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ButtonState {
    Released = 0,
    Pressed = 1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Относительное движение мыши (для игр с захватом курсора)
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },

    /// Абсолютное движение мыши (для обычного рабочего стола, координаты в пикселях целевого дисплея)
    MouseMoveAbsolute {
        x: u32,
        y: u32,
    },

    /// Нажатие/отпускание кнопки мыши
    MouseButton {
        button: MouseButton,
        state: ButtonState,
    },

    /// Прокрутка колеса мыши (вертикальная и горизонтальная)
    MouseWheel {
        delta_y: i16,
        delta_x: i16,
    },

    /// Клавиатурное событие с физическим Windows Scan Code
    Keyboard {
        scan_code: u16,
        is_extended: bool,
        #[serde(with = "key_state")]
        is_down: bool,
    },
    Snapshot(HeldInput),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HeldInput {
    keys: [u64; 8],
    buttons: u8,
}

impl HeldInput {
    pub fn held_key_count(&self) -> usize {
        self.keys
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    pub fn is_valid(&self) -> bool {
        (self.buttons & !VALID_BUTTONS_MASK) == 0 && self.held_key_count() <= MAX_SNAPSHOT_HELD_KEYS
    }

    pub fn apply(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Keyboard {
                scan_code,
                is_down,
                is_extended,
            } if scan_code <= 255 => {
                let index = scan_code as usize + 256 * is_extended as usize;
                let word = &mut self.keys[index / 64];
                let bit = 1 << (index % 64);
                if is_down {
                    *word |= bit;
                } else {
                    *word &= !bit;
                }
            }
            InputEvent::MouseButton { button, state } => {
                let bit = 1 << button as u8;
                if state == ButtonState::Pressed {
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
            }
            InputEvent::Snapshot(ref state) => {
                self.keys = state.keys;
                self.buttons = state.buttons & VALID_BUTTONS_MASK;
            }
            _ => {}
        }
    }

    pub fn changes(&self, desired: &Self, mut emit: impl FnMut(InputEvent)) {
        let mut remaining_key_presses = MAX_SNAPSHOT_HELD_KEYS;
        for down in [false, true] {
            for (i, (&have, &want)) in self.keys.iter().zip(&desired.keys).enumerate() {
                let mut changed = if down { want & !have } else { have & !want };
                while changed != 0 {
                    if down {
                        if remaining_key_presses == 0 {
                            break;
                        }
                        remaining_key_presses -= 1;
                    }
                    let key = i * 64 + changed.trailing_zeros() as usize;
                    emit(InputEvent::keyboard((key % 256) as u16, down, key >= 256));
                    changed &= changed - 1;
                }
            }
            for button in [
                MouseButton::Left,
                MouseButton::Right,
                MouseButton::Middle,
                MouseButton::X1,
                MouseButton::X2,
            ] {
                let bit = 1 << button as u8;
                if (self.buttons ^ desired.buttons) & bit != 0
                    && (desired.buttons & bit != 0) == down
                {
                    emit(InputEvent::MouseButton {
                        button,
                        state: if down {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                    });
                }
            }
        }
    }
}

/// Сетевой пакет ввода, привязанный к сессии и защищенный от спуфинга
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputPacket {
    pub session_id: u64,
    pub sequence: u32,
    pub event: InputEvent,
}

impl InputPacket {
    pub fn new(session_id: u64, sequence: u32, event: InputEvent) -> Self {
        Self {
            session_id,
            sequence,
            event,
        }
    }

    /// Сериализация в сетевую датаграмму с префиксом MSG_TYPE_INPUT
    pub fn to_packet(&self) -> Result<Vec<u8>, bincode::Error> {
        let mut buf = Vec::with_capacity(40);
        buf.push(crate::packet::MSG_TYPE_INPUT);
        bincode::serialize_into(&mut buf, self)?;
        Ok(buf)
    }

    /// Сериализация в предоставленный срез памяти без динамических аллокаций (Zero-Allocation)
    pub fn write_to_slice(&self, out_buf: &mut [u8]) -> Result<usize, bincode::Error> {
        if out_buf.is_empty() {
            return Err(bincode::ErrorKind::SizeLimit.into());
        }
        let mut cursor = std::io::Cursor::new(&mut out_buf[1..]);
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(MAX_INPUT_PACKET_SIZE)
            .serialize_into(&mut cursor, self)?;
        let written = cursor.position() as usize;
        out_buf[0] = crate::packet::MSG_TYPE_INPUT;
        Ok(1 + written)
    }

    /// Строгая десериализация из сетевой датаграммы с префиксом MSG_TYPE_INPUT с лимитом размера
    pub fn from_packet(packet: &[u8]) -> Result<Self, bincode::Error> {
        if packet.first() == Some(&crate::packet::MSG_TYPE_INPUT) {
            let body = &packet[1..];
            if body.len() as u64 > MAX_INPUT_PACKET_SIZE {
                return Err(bincode::ErrorKind::SizeLimit.into());
            }
            bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .reject_trailing_bytes()
                .with_limit(MAX_INPUT_PACKET_SIZE)
                .deserialize(body)
        } else {
            Err(
                bincode::ErrorKind::Custom("Пакет не содержит префикс MSG_TYPE_INPUT".to_string())
                    .into(),
            )
        }
    }
}

impl InputEvent {
    pub fn keyboard(scan_code: u16, is_down: bool, is_extended: bool) -> Self {
        Self::Keyboard {
            scan_code,
            is_down,
            is_extended,
        }
    }

    /// Быстрая бинарная сериализация события ввода
    pub fn to_bytes(&self) -> Result<Vec<u8>, bincode::Error> {
        bincode::serialize(self)
    }

    /// Десериализация бинарного пакета ввода с защитой от OOM
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, bincode::Error> {
        if bytes.len() as u64 > MAX_INPUT_PACKET_SIZE {
            return Err(bincode::ErrorKind::SizeLimit.into());
        }
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .reject_trailing_bytes()
            .with_limit(MAX_INPUT_PACKET_SIZE)
            .deserialize(bytes)
    }
}

// Protocol v1 uses a fixed-width ButtonState discriminant, not a one-byte bool.
mod key_state {
    use super::ButtonState;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(down: &bool, serializer: S) -> Result<S::Ok, S::Error> {
        let state = if *down {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        state.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        Ok(ButtonState::deserialize(deserializer)? == ButtonState::Pressed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_matches_v1_wire_format() {
        for (down, state) in [(true, ButtonState::Pressed), (false, ButtonState::Released)] {
            let legacy = bincode::serialize(&(4u32, 0x5bu16, true, state)).unwrap();
            let event = InputEvent::keyboard(0x5b, down, true);
            assert_eq!(event.to_bytes().unwrap(), legacy);
            assert_eq!(InputEvent::from_bytes(&legacy).unwrap(), event);
        }
    }

    #[test]
    fn snapshot_masks_buttons_and_bounds_key_press_expansion() {
        let rogue = HeldInput {
            keys: [!0u64; 8],
            buttons: 0xFF,
        };
        assert!(!rogue.is_valid());
        assert_eq!(rogue.held_key_count(), 512);

        let mut held = HeldInput::default();
        held.apply(&InputEvent::Snapshot(rogue.clone()));
        assert_eq!(held.buttons, VALID_BUTTONS_MASK);

        let mut emitted_keys = 0usize;
        let mut emitted_buttons = 0usize;
        HeldInput::default().changes(&rogue, |event| match event {
            InputEvent::Keyboard { is_down: true, .. } => emitted_keys += 1,
            InputEvent::MouseButton {
                state: ButtonState::Pressed,
                ..
            } => emitted_buttons += 1,
            other => panic!("unexpected event: {other:?}"),
        });
        assert_eq!(emitted_keys, MAX_SNAPSHOT_HELD_KEYS);
        assert_eq!(emitted_buttons, 5);

        // Releases are never capped so full held state can always clear.
        let mut released_keys = 0usize;
        let mut released_buttons = 0usize;
        held.changes(&HeldInput::default(), |event| match event {
            InputEvent::Keyboard { is_down: false, .. } => released_keys += 1,
            InputEvent::MouseButton {
                state: ButtonState::Released,
                ..
            } => released_buttons += 1,
            other => panic!("unexpected event: {other:?}"),
        });
        assert_eq!(released_keys, 512);
        assert_eq!(released_buttons, 5);

        let mut clean = HeldInput::default();
        clean.apply(&InputEvent::Snapshot(HeldInput {
            keys: [0; 8],
            buttons: 0b1100_0001,
        }));
        assert_eq!(clean, HeldInput::default());
        assert!(clean.is_valid());
    }

    #[test]
    fn input_rejects_trailing_bytes_and_preserves_prefix_on_short_slice() {
        let packet = InputPacket::new(7, 1, InputEvent::Snapshot(HeldInput::default()));
        let mut wire = packet.to_packet().unwrap();
        assert_eq!(wire.len(), 82);
        wire.push(0);
        assert!(InputPacket::from_packet(&wire).is_err());

        let mut event_wire = InputEvent::MouseMoveRelative { dx: 1, dy: 2 }
            .to_bytes()
            .unwrap();
        event_wire.push(0);
        assert!(InputEvent::from_bytes(&event_wire).is_err());

        let mut short = [0xAAu8; 4];
        assert!(packet.write_to_slice(&mut short).is_err());
        assert_eq!(short[0], 0xAA);
    }
}
