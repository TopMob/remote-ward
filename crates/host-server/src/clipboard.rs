use clipboard_win::{get_clipboard_string, seq_num, set_clipboard_string};
use core_protocol::ControlMessage;
use std::num::NonZeroU32;

const LIMIT: usize = 1100;
#[derive(Default)]
pub struct Exchange {
    ready: bool,
    local: Option<NonZeroU32>,
    serial: u64,
    received: u64,
    pending: Option<String>,
}
impl Exchange {
    pub fn new() -> Self {
        Self {
            local: seq_num(),
            ..Self::default()
        }
    }
    pub fn receive(&mut self, serial: u64, ack: u64, text: Option<String>) {
        self.ready = true;
        if ack == self.serial {
            self.pending = None;
        }
        if serial <= self.received {
            return;
        }
        if let Some(value) = text {
            if value.is_empty() || value.len() > LIMIT || value.contains('\0') {
                return;
            }
            if set_clipboard_string(&value).is_err() {
                return;
            }
            self.local = seq_num();
            self.pending = None;
        }
        self.received = serial;
    }
    pub fn packet(&mut self, session_id: u64) -> ControlMessage {
        let now = seq_num();
        if self.ready && now.is_some() && self.local != now {
            self.pending = None;
            if let Ok(text) = get_clipboard_string() {
                if seq_num() == now {
                    self.local = now;
                    self.serial += 1;
                    if !text.is_empty() && text.len() <= LIMIT {
                        self.pending = Some(text);
                    }
                }
            }
        }
        ControlMessage::Clipboard {
            session_id,
            serial: self.serial,
            ack: self.received,
            text: self.pending.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_ack_clears_pending_and_old_updates_are_ignored() {
        let mut state = Exchange {
            serial: 3,
            received: 5,
            pending: Some("Привет".into()),
            ..Default::default()
        };
        state.receive(4, 2, Some("old".into()));
        assert_eq!(state.pending.as_deref(), Some("Привет"));
        state.receive(6, 3, Some("x".repeat(LIMIT + 1)));
        assert!(state.pending.is_none());
        assert_eq!(state.received, 5);
    }

    #[test]
    fn unicode_fits_control_datagram() {
        let text = "Я".repeat(LIMIT / 2);
        let message = ControlMessage::Clipboard {
            session_id: 7,
            serial: 1,
            ack: 0,
            text: Some(text.clone()),
        };
        let bytes = message.to_packet().unwrap();
        assert!(bytes.len() < 1200);
        assert!(matches!(ControlMessage::from_packet(&bytes).unwrap(),
            ControlMessage::Clipboard { session_id: 7, text: Some(value), .. } if value == text));
    }
}
