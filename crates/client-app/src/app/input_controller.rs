use super::*;

pub(super) type TimedInput = (Option<Instant>, InputEvent);

const INPUT_QUEUE_CAPACITY: usize = 512;
const INPUT_MOVE_DEPTH_LIMIT: usize = 256;

fn is_move_event(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::MouseMoveRelative { .. } | InputEvent::MouseMoveAbsolute { .. }
    )
}

#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::Sender<TimedInput>,
    measure: bool,
}

impl InputSender {
    pub(super) fn channel() -> (Self, mpsc::Receiver<TimedInput>) {
        let (tx, rx) = mpsc::channel(INPUT_QUEUE_CAPACITY);
        (
            Self {
                tx,
                measure: std::env::var_os("REMOTE_WARD_BENCH_DIR").is_some(),
            },
            rx,
        )
    }

    pub fn send(&self, event: InputEvent) -> Result<(), mpsc::error::SendError<InputEvent>> {
        if self.tx.is_closed() {
            return Err(mpsc::error::SendError(event));
        }
        let is_move = is_move_event(&event);
        if is_move {
            let queued = INPUT_QUEUE_CAPACITY.saturating_sub(self.tx.capacity());
            if queued >= INPUT_MOVE_DEPTH_LIMIT {
                return Ok(());
            }
        }
        self.tx
            .try_send((self.measure.then(Instant::now), event))
            .or_else(|err| match err {
                mpsc::error::TrySendError::Full(_) if is_move && !self.tx.is_closed() => Ok(()),
                mpsc::error::TrySendError::Full(timed)
                | mpsc::error::TrySendError::Closed(timed) => Err(mpsc::error::SendError(timed.1)),
            })
    }
}

pub(super) fn release_event(event: &InputEvent) -> bool {
    match event {
        InputEvent::Snapshot(state) => *state == Default::default(),
        InputEvent::Keyboard { is_down: false, .. }
        | InputEvent::MouseButton {
            state: ButtonState::Released,
            ..
        } => true,
        _ => false,
    }
}

#[test]
fn disconnect_drains_releases_in_order_and_reconnect_starts_empty() {
    let (tx, mut rx) = InputSender::channel();
    let mut held = core_protocol::HeldInput::default();
    let down = InputEvent::keyboard(0x20, true, false);
    held.apply(&down);
    let button = |state| InputEvent::MouseButton {
        button: MouseButton::Left,
        state,
    };
    for event in [
        down,
        button(ButtonState::Pressed),
        InputEvent::Snapshot(held),
        InputEvent::keyboard(0x20, false, false),
        button(ButtonState::Released),
        InputEvent::Snapshot(Default::default()),
    ] {
        tx.send(event).unwrap();
    }
    let mut drained = vec![];
    while let Ok((_, ev)) = rx.try_recv() {
        if release_event(&ev) {
            drained.push(ev);
        }
    }
    assert_eq!(
        drained,
        [
            InputEvent::keyboard(0x20, false, false),
            button(ButtonState::Released),
            InputEvent::Snapshot(Default::default())
        ]
    );
    drop(rx);
    let (_, mut new_rx) = InputSender::channel();
    assert!(tx.send(button(ButtonState::Pressed)).is_err());
    assert!(new_rx.try_recv().is_err());
}

#[test]
fn bounded_input_drops_excess_moves_and_preserves_discrete_and_release_events() {
    let (tx, mut rx) = InputSender::channel();
    for i in 0..INPUT_MOVE_DEPTH_LIMIT {
        let ev = if i % 2 == 0 {
            InputEvent::MouseMoveRelative { dx: 1, dy: 0 }
        } else {
            InputEvent::MouseMoveAbsolute {
                x: i as u32,
                y: i as u32,
            }
        };
        tx.send(ev).unwrap();
    }
    tx.send(InputEvent::MouseMoveRelative { dx: 5, dy: 5 })
        .unwrap();
    tx.send(InputEvent::MouseMoveAbsolute { x: 999, y: 999 })
        .unwrap();

    for i in 0..(INPUT_QUEUE_CAPACITY - INPUT_MOVE_DEPTH_LIMIT - 2) {
        let ev = match i % 3 {
            0 => InputEvent::keyboard(0x1e, true, false),
            1 => InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            _ => InputEvent::MouseWheel {
                delta_y: 120,
                delta_x: 0,
            },
        };
        tx.send(ev).unwrap();
    }
    tx.send(InputEvent::keyboard(0x1e, false, false)).unwrap();
    tx.send(InputEvent::Snapshot(Default::default())).unwrap();
    assert!(tx.send(InputEvent::keyboard(0x1f, true, false)).is_err());

    let mut moves = 0usize;
    let mut discrete = 0usize;
    let mut last = None;
    while let Ok((_, ev)) = rx.try_recv() {
        if is_move_event(&ev) {
            moves += 1;
        } else {
            discrete += 1;
        }
        last = Some(ev);
    }
    assert_eq!(moves, INPUT_MOVE_DEPTH_LIMIT);
    assert_eq!(discrete, INPUT_QUEUE_CAPACITY - INPUT_MOVE_DEPTH_LIMIT);
    assert_eq!(last, Some(InputEvent::Snapshot(Default::default())));

    for _ in 0..INPUT_MOVE_DEPTH_LIMIT {
        tx.send(InputEvent::MouseMoveRelative { dx: 1, dy: 1 })
            .unwrap();
    }
    drop(rx);
    assert!(tx
        .send(InputEvent::MouseMoveRelative { dx: 2, dy: 2 })
        .is_err());
}

#[derive(Default)]
pub(super) struct HeldMouseButtons(u8);

impl HeldMouseButtons {
    pub(super) fn forward(&mut self, tx: &InputSender, button: MouseButton, state: ButtonState) {
        let bit = 1u8 << (button as u8);
        let pressed = state == ButtonState::Pressed;
        if (self.0 & bit != 0) == pressed {
            return;
        }
        if tx.send(InputEvent::MouseButton { button, state }).is_ok() {
            self.0 ^= bit;
        }
    }

    pub(super) fn release(&mut self, tx: &InputSender) {
        // An unmatched right-button up can open the desktop context menu.
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            self.forward(tx, button, ButtonState::Released);
        }
        self.0 = 0;
    }
}

fn remote_input(focused: bool, overlay: bool, live: bool, relative: bool) -> Option<bool> {
    (focused && !overlay && live).then_some(relative)
}

#[test]
fn held_mouse_buttons_deduplicate_and_release_cleanly() {
    let (tx, mut rx) = InputSender::channel();
    let mut held = HeldMouseButtons::default();
    held.forward(&tx, MouseButton::Left, ButtonState::Released);
    held.forward(&tx, MouseButton::Left, ButtonState::Pressed);
    held.forward(&tx, MouseButton::Left, ButtonState::Pressed);
    held.forward(&tx, MouseButton::Right, ButtonState::Pressed);
    held.release(&tx);
    held.release(&tx);
    let mut events = Vec::new();
    while let Ok((_, ev)) = rx.try_recv() {
        events.push(ev);
    }
    assert_eq!(
        events,
        [
            InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                state: ButtonState::Pressed,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Released,
            },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                state: ButtonState::Released,
            },
        ]
    );
}

#[test]
fn hud_and_recovery_only_restore_capture_to_a_focused_live_session() {
    for relative in [false, true] {
        assert_eq!(remote_input(true, false, true, relative), Some(relative));
        assert_eq!(remote_input(true, true, true, relative), None);
        assert_eq!(remote_input(true, false, false, relative), None);
        assert_eq!(remote_input(false, false, true, relative), None);
        assert_eq!(remote_input(true, false, true, relative), Some(relative));
    }
}

impl RemoteWardClientApp {
    pub(super) fn shortcut_failure(&mut self, error: String) {
        if self.shortcut_error.as_ref() != Some(&error) {
            tracing::error!("Shortcut capture: {error}");
        }
        self.shortcut_error = Some(error);
        self.shortcut_retry = Some(Instant::now() + Duration::from_secs(2));
    }

    pub(super) fn maintain_keyboard_worker(&mut self) {
        if self
            .shortcuts
            .as_ref()
            .is_some_and(shortcuts::ShortcutHook::finished)
        {
            if let Some(mut worker) = self.shortcuts.take() {
                let error = worker
                    .stop()
                    .unwrap_or_else(|| "Поток клавиатуры завершён".into());
                self.shortcut_failure(error);
            }
        }
        if self.shortcuts.is_none() && self.shortcut_retry.is_none_or(|t| Instant::now() >= t) {
            if let Some(hwnd) = self.get_hwnd() {
                match shortcuts::ShortcutHook::install(hwnd, self.keyboard.clone()) {
                    Ok(hook) => {
                        self.shortcuts = Some(hook);
                        self.shortcut_retry = None;
                    }
                    Err(e) => self.shortcut_failure(e.to_string()),
                }
            }
        }
    }

    pub(super) fn sync_stream_input(&mut self) {
        let focused = self.window.as_ref().is_some_and(Window::has_focus);
        let route = self.session.as_ref().and_then(|session| {
            remote_input(
                focused,
                self.launcher_ui.show_overlay,
                session.accepts_input(),
                self.launcher_ui.relative_mouse,
            )
            .map(|capture| (session, capture))
        });
        if let Some((session, capture)) = route {
            self.keyboard.resume(&session.input_tx);
            self.set_mouse_capture(capture);
        } else {
            self.keyboard.pause();
            self.set_mouse_capture(false);
            if let Some(ref session) = self.session {
                self.held_mouse.release(&session.input_tx);
            }
        }
    }

    pub(super) fn set_mouse_capture(&mut self, capture: bool) {
        if self.mouse_captured == capture {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let mode = if capture {
            winit::window::CursorGrabMode::Confined
        } else {
            winit::window::CursorGrabMode::None
        };
        if let Err(e) = window.set_cursor_grab(mode) {
            tracing::warn!("Cursor grab {mode:?}: {e}");
            if capture {
                self.launcher_ui.relative_mouse = false;
                return;
            }
        }
        window.set_cursor_visible(!capture);
        self.mouse_captured = capture;
    }

    pub(super) fn release_held_inputs(&mut self) {
        self.keyboard.pause();
        self.set_mouse_capture(false);
        if let Some(ref session) = self.session {
            self.held_mouse.release(&session.input_tx);
            let _ = session
                .input_tx
                .send(InputEvent::Snapshot(Default::default()));
        }
    }
}
pub(super) fn cursor_pixel(
    (x, y): (f64, f64),
    (ox, oy, w, h): (f64, f64, f64, f64),
    (fw, fh): (u32, u32),
) -> Option<(u32, u32)> {
    let axis = |v: f64, origin: f64, extent: f64, pixels: u32| {
        let local = v - origin;
        if pixels == 0 || extent < 1. || !(0.0..extent).contains(&local) {
            return None;
        }
        Some(((local / (extent - 1.).max(1.)).min(1.) * (pixels - 1) as f64).round() as u32)
    };
    Some((axis(x, ox, w, fw)?, axis(y, oy, h, fh)?))
}
