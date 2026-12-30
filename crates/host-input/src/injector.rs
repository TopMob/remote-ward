use parking_lot::{Mutex, RwLock};
use std::collections::HashSet;
use std::io::Write;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::error::InputError;
use core_protocol::{ButtonState, HeldInput, InputEvent, MouseButton};

/// Local Win32 event marker only. Never serialized or used for authentication.
pub const REMOTE_WARD_KEYBOARD_TAG: usize = usize::from_le_bytes(*b"RWKey001");

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
const MAX_PRESSED_KEYS: usize = 64;
const VIRTUAL_SCREEN_CACHE_TTL: Duration = Duration::from_millis(500);
const VIRTUAL_SCREEN_READ_RETRIES: usize = 4;

fn validate_scancode(scan_code: u16) -> Result<(), InputError> {
    if scan_code == 0 || scan_code >= 0x80 {
        return Err(InputError::InvalidParameters(format!(
            "Недопустимый скан-код клавиатуры: {scan_code:#06x}"
        )));
    }
    Ok(())
}

fn would_form_ctrl_alt_del(
    pressed: &HashSet<(u16, bool)>,
    scan_code: u16,
    is_extended: bool,
) -> bool {
    let has = |sc: u16, ext: bool| {
        (sc == scan_code && ext == is_extended) || pressed.contains(&(sc, ext))
    };
    let ctrl = has(0x1D, false) || has(0x1D, true);
    let alt = has(0x38, false) || has(0x38, true);
    let del = has(0x53, true);
    ctrl && alt && del
}

fn validate_snapshot(desired: &HeldInput) -> Result<(), InputError> {
    if !desired.is_valid() {
        let count = desired.held_key_count();
        let message = if count > core_protocol::MAX_SNAPSHOT_HELD_KEYS {
            format!(
                "Превышен лимит одновременно зажатых клавиш в снимке ({count} > {})",
                core_protocol::MAX_SNAPSHOT_HELD_KEYS
            )
        } else {
            "Некорректная маска кнопок мыши в снимке ввода".into()
        };
        return Err(InputError::InvalidParameters(message));
    }

    let empty = HeldInput::default();
    let mut error = None;
    let mut key_count = 0usize;
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_del = false;

    empty.changes(desired, |event| {
        if error.is_some() {
            return;
        }
        if let InputEvent::Keyboard {
            scan_code,
            is_extended,
            is_down: true,
        } = event
        {
            if let Err(err) = validate_scancode(scan_code) {
                error = Some(err);
                return;
            }
            key_count += 1;
            if key_count > MAX_PRESSED_KEYS {
                error = Some(InputError::InvalidParameters(format!(
                    "Превышен лимит одновременно зажатых клавиш ({MAX_PRESSED_KEYS})"
                )));
                return;
            }
            if scan_code == 0x1D {
                has_ctrl = true;
            } else if scan_code == 0x38 {
                has_alt = true;
            } else if scan_code == 0x53 && is_extended {
                has_del = true;
            }
        }
    });

    if let Some(err) = error {
        return Err(err);
    }
    if has_ctrl && has_alt && has_del {
        return Err(InputError::InvalidParameters("Ctrl+Alt+Del".into()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MonitorGeometry {
    offset_x: i32,
    offset_y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VirtualScreenBounds {
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
}

impl VirtualScreenBounds {
    fn new(origin_x: i32, origin_y: i32, width: i32, height: i32) -> Result<Self, InputError> {
        if width <= 0 || height <= 0 {
            return Err(InputError::InvalidParameters(format!(
                "Некорректные размеры виртуального экрана: {width}x{height}"
            )));
        }
        Ok(Self {
            origin_x,
            origin_y,
            width,
            height,
        })
    }

    fn normalize(self, x: i32, y: i32) -> (i32, i32) {
        let axis = |v: i32, origin: i32, size: i32| {
            let span = i64::from(size);
            (((i64::from(v) - i64::from(origin)) * 65536 + 32768) / span).clamp(0, 65535) as i32
        };
        (
            axis(x, self.origin_x, self.width),
            axis(y, self.origin_y, self.height),
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedVirtualScreen {
    bounds: VirtualScreenBounds,
    fetched_at: Instant,
}

#[derive(Debug, Default)]
struct VirtualScreenCache {
    generation: u64,
    entry: Option<CachedVirtualScreen>,
}

fn read_win32_virtual_screen() -> Result<VirtualScreenBounds, InputError> {
    let sample = || {
        // SAFETY: GetSystemMetrics takes constant SM_*VIRTUALSCREEN indices with no pointers.
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    };
    let mut prev = sample();
    for _ in 0..VIRTUAL_SCREEN_READ_RETRIES {
        let curr = sample();
        if curr == prev {
            return VirtualScreenBounds::new(curr.0, curr.1, curr.2, curr.3);
        }
        prev = curr;
    }
    Err(InputError::InvalidParameters(
        "Не удалось получить согласованные границы виртуального экрана".into(),
    ))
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

#[derive(Default)]
struct InputState {
    pressed_keys: HashSet<(u16, bool)>,
    pressed_mouse_buttons: HashSet<MouseButton>,
}

impl InputState {
    fn apply_change(&mut self, change: StateChange) {
        match change {
            StateChange::Key {
                scan_code,
                is_extended,
                is_down: true,
            } => {
                if self.pressed_keys.len() < MAX_PRESSED_KEYS {
                    self.pressed_keys.insert((scan_code, is_extended));
                }
            }
            StateChange::Key {
                scan_code,
                is_extended,
                is_down: false,
            } => {
                self.pressed_keys.remove(&(scan_code, is_extended));
            }
            StateChange::Mouse {
                button,
                state: ButtonState::Pressed,
            } => {
                self.pressed_mouse_buttons.insert(button);
            }
            StateChange::Mouse {
                button,
                state: ButtonState::Released,
            } => {
                self.pressed_mouse_buttons.remove(&button);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StateChange {
    Key {
        scan_code: u16,
        is_extended: bool,
        is_down: bool,
    },
    Mouse {
        button: MouseButton,
        state: ButtonState,
    },
}

enum InputBuf {
    Inline([INPUT; 2], usize),
    Heap(Vec<INPUT>),
}

impl InputBuf {
    fn new(capacity_hint: usize) -> Self {
        if capacity_hint <= 2 {
            Self::Inline([INPUT::default(); 2], 0)
        } else {
            Self::Heap(Vec::with_capacity(capacity_hint))
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Inline(_, len) => *len,
            Self::Heap(vec) => vec.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn push(&mut self, input: INPUT) {
        match self {
            Self::Inline(buf, len) if *len < buf.len() => {
                buf[*len] = input;
                *len += 1;
            }
            Self::Inline(buf, len) => {
                let mut vec = Vec::with_capacity(*len + 4);
                vec.extend_from_slice(&buf[..*len]);
                vec.push(input);
                *self = Self::Heap(vec);
            }
            Self::Heap(vec) => vec.push(input),
        }
    }

    fn as_slice(&self) -> &[INPUT] {
        match self {
            Self::Inline(buf, len) => &buf[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

enum ChangeBuf {
    Empty,
    One(usize, StateChange),
    Many(Vec<(usize, StateChange)>),
}

impl ChangeBuf {
    fn push(&mut self, idx: usize, change: StateChange) {
        match self {
            Self::Empty => *self = Self::One(idx, change),
            Self::One(first_idx, first_change) => {
                *self = Self::Many(vec![(*first_idx, *first_change), (idx, change)]);
            }
            Self::Many(vec) => vec.push((idx, change)),
        }
    }

    fn apply_prefix(&self, state: &mut InputState, applied_count: usize) {
        match self {
            Self::Empty => {}
            Self::One(idx, change) => {
                if *idx < applied_count {
                    state.apply_change(*change);
                }
            }
            Self::Many(vec) => {
                for &(idx, change) in vec {
                    if idx < applied_count {
                        state.apply_change(change);
                    }
                }
            }
        }
    }
}

fn mouse_move_relative_input(dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_move_absolute_input(dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ..Default::default()
            },
        },
    }
}

fn mouse_button_input(button: MouseButton, state: ButtonState) -> INPUT {
    let pressed = state == ButtonState::Pressed;
    let (flags, mouse_data) = match button {
        MouseButton::Left => (
            if pressed {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
            0,
        ),
        MouseButton::Right => (
            if pressed {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
            0,
        ),
        MouseButton::Middle => (
            if pressed {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
            0,
        ),
        MouseButton::X1 => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON1,
        ),
        MouseButton::X2 => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON2,
        ),
    };
    INPUT {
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
    }
}

fn keyboard_input(scan_code: u16, is_extended: bool, is_down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if is_extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !is_down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan_code,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: REMOTE_WARD_KEYBOARD_TAG,
            },
        },
    }
}

fn apply_send_result(
    state: &mut InputState,
    changes: &ChangeBuf,
    total_inputs: usize,
    result: &Result<(), InputError>,
) {
    let applied_count = match result {
        Ok(()) => total_inputs,
        Err(InputError::SendInputFailed { sent, .. }) => (*sent as usize).min(total_inputs),
        Err(_) => 0,
    };
    changes.apply_prefix(state, applied_count);
}

fn log_release_error(err: &InputError, keys: usize, buttons: usize) {
    let _ = writeln!(
        std::io::stderr(),
        "host-input: failed to release held input ({keys} keys, {buttons} buttons remain): {err}"
    );
}

/// Высокоточный инжектор пользовательского ввода в Windows с отслеживанием зажатых клавиш.
///
/// Порядок захвата блокировок: `state` -> `geometry` -> `virtual_screen`.
pub struct WindowsInputInjector {
    geometry: RwLock<MonitorGeometry>,
    virtual_screen: RwLock<VirtualScreenCache>,
    state: Mutex<InputState>,
}

impl WindowsInputInjector {
    /// Создает инжектор с автоматическим определением разрешения основного экрана
    pub fn new() -> Self {
        // SAFETY: GetSystemMetrics takes constant SM_CXSCREEN/SM_CYSCREEN indices with no pointers.
        let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        // SAFETY: GetSystemMetrics takes constant SM_CXSCREEN/SM_CYSCREEN indices with no pointers.
        let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };

        Self {
            geometry: RwLock::new(MonitorGeometry {
                offset_x: 0,
                offset_y: 0,
                width: if screen_width > 0 {
                    screen_width as u32
                } else {
                    1920
                },
                height: if screen_height > 0 {
                    screen_height as u32
                } else {
                    1080
                },
            }),
            virtual_screen: RwLock::new(VirtualScreenCache::default()),
            state: Mutex::new(InputState::default()),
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
            virtual_screen: RwLock::new(VirtualScreenCache::default()),
            state: Mutex::new(InputState::default()),
        }
    }

    /// Обновление целевых габаритов экрана при смене монитора или разрешения
    pub fn update_dimensions(&self, width: u32, height: u32) {
        if width == 0 && height == 0 {
            return;
        }
        {
            let mut geom = self.geometry.write();
            if width > 0 {
                geom.width = width;
            }
            if height > 0 {
                geom.height = height;
            }
        }
        self.invalidate_virtual_screen();
    }

    /// Обновление виртуальных координат и размеров активного монитора (для multi-monitor)
    pub fn update_region(&self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        {
            let mut geom = self.geometry.write();
            geom.offset_x = origin_x;
            geom.offset_y = origin_y;
            geom.width = width;
            geom.height = height;
        }
        self.invalidate_virtual_screen();
    }

    /// Сбрасывает кэш границ виртуального рабочего стола, чтобы следующий абсолютный ход перечитал их.
    pub fn invalidate_virtual_screen(&self) {
        let mut cache = self.virtual_screen.write();
        cache.generation = cache.generation.wrapping_add(1);
        cache.entry = None;
    }

    /// Перечитывает и кэширует границы виртуального рабочего стола.
    pub fn refresh_virtual_screen(&self) -> Result<(), InputError> {
        let bounds = read_win32_virtual_screen()?;
        let mut cache = self.virtual_screen.write();
        cache.generation = cache.generation.wrapping_add(1);
        cache.entry = Some(CachedVirtualScreen {
            bounds,
            fetched_at: Instant::now(),
        });
        Ok(())
    }

    /// Атомарный снимок текущей геометрии активного монитора `(offset_x, offset_y, width, height)`.
    pub fn region_snapshot(&self) -> (i32, i32, u32, u32) {
        let geom = *self.geometry.read();
        (geom.offset_x, geom.offset_y, geom.width, geom.height)
    }

    /// Возвращает текущее множество зажатых скан-кодов клавиш (для тестирования и верификации)
    pub fn pressed_keys(&self) -> HashSet<(u16, bool)> {
        self.state.lock().pressed_keys.clone()
    }

    /// Возвращает текущее множество зажатых кнопок мыши (для тестирования и верификации)
    pub fn pressed_mouse_buttons(&self) -> HashSet<MouseButton> {
        self.state.lock().pressed_mouse_buttons.clone()
    }

    /// Проверяет, зажата ли конкретная клавиша
    pub fn is_key_pressed(&self, scan_code: u16, is_extended: bool) -> bool {
        self.state
            .lock()
            .pressed_keys
            .contains(&(scan_code, is_extended))
    }

    /// Проверяет, зажата ли конкретная кнопка мыши
    pub fn is_mouse_button_pressed(&self, button: MouseButton) -> bool {
        self.state.lock().pressed_mouse_buttons.contains(&button)
    }

    /// Инжекция одного события ввода в ОС
    pub fn inject(&self, event: &InputEvent) -> Result<(), InputError> {
        self.inject_batch_with(
            std::slice::from_ref(event),
            Instant::now(),
            read_win32_virtual_screen,
            |inputs| self.send(inputs),
        )
    }

    /// Инжекция пакета событий ввода с объединением смежных движений мыши и одним вызовом `SendInput`.
    pub fn inject_batch(&self, events: &[InputEvent]) -> Result<(), InputError> {
        self.inject_batch_with(
            events,
            Instant::now(),
            read_win32_virtual_screen,
            |inputs| self.send(inputs),
        )
    }

    fn resolve_virtual_screen_with<M>(
        &self,
        now: Instant,
        metrics_fn: &mut M,
    ) -> Result<VirtualScreenBounds, InputError>
    where
        M: FnMut() -> Result<VirtualScreenBounds, InputError>,
    {
        let generation = {
            let cache = self.virtual_screen.read();
            if let Some(entry) = cache.entry {
                if now.saturating_duration_since(entry.fetched_at) < VIRTUAL_SCREEN_CACHE_TTL {
                    return Ok(entry.bounds);
                }
            }
            cache.generation
        };

        let bounds = metrics_fn()?;
        let mut cache = self.virtual_screen.write();
        if cache.generation == generation {
            cache.entry = Some(CachedVirtualScreen {
                bounds,
                fetched_at: now,
            });
        }
        Ok(bounds)
    }

    #[cfg(test)]
    fn inject_with_sender<F>(&self, event: &InputEvent, send_fn: F) -> Result<(), InputError>
    where
        F: FnMut(&[INPUT]) -> Result<(), InputError>,
    {
        self.inject_batch_with(
            std::slice::from_ref(event),
            Instant::now(),
            || VirtualScreenBounds::new(0, 0, 1920, 1080),
            send_fn,
        )
    }

    fn inject_batch_with<M, F>(
        &self,
        events: &[InputEvent],
        now: Instant,
        mut metrics_fn: M,
        mut send_fn: F,
    ) -> Result<(), InputError>
    where
        M: FnMut() -> Result<VirtualScreenBounds, InputError>,
        F: FnMut(&[INPUT]) -> Result<(), InputError>,
    {
        if events.is_empty() {
            return Ok(());
        }

        let mut state = self.state.lock();
        let geom = *self.geometry.read();
        let mut virtual_screen: Option<VirtualScreenBounds> = None;
        let mut inputs = InputBuf::new(events.len());
        let mut changes = ChangeBuf::Empty;
        let mut pending_rel: Option<(i32, i32)> = None;
        let mut pending_abs: Option<(u32, u32)> = None;
        let mut sim_keys: Option<HashSet<(u16, bool)>> = None;
        let mut sim_buttons: Option<HashSet<MouseButton>> = None;

        let flush_moves = |inputs: &mut InputBuf,
                           pending_rel: &mut Option<(i32, i32)>,
                           pending_abs: &mut Option<(u32, u32)>,
                           virtual_screen: &mut Option<VirtualScreenBounds>,
                           metrics_fn: &mut M|
         -> Result<(), InputError> {
            if let Some((dx, dy)) = pending_rel.take() {
                if dx != 0 || dy != 0 {
                    inputs.push(mouse_move_relative_input(dx, dy));
                }
            }
            if let Some((x, y)) = pending_abs.take() {
                let bounds = match *virtual_screen {
                    Some(bounds) => bounds,
                    None => {
                        let resolved = self.resolve_virtual_screen_with(now, metrics_fn)?;
                        *virtual_screen = Some(resolved);
                        resolved
                    }
                };
                let (clamped_x, clamped_y) = clamp_absolute_cursor(geom, x, y);
                let (dx, dy) = bounds.normalize(clamped_x, clamped_y);
                inputs.push(mouse_move_absolute_input(dx, dy));
            }
            Ok(())
        };

        let needs_sim = events.len() > 1 || matches!(events[0], InputEvent::Snapshot(_));
        for event in events {
            match event {
                InputEvent::MouseMoveRelative { dx, dy } => {
                    if pending_abs.is_some() {
                        flush_moves(
                            &mut inputs,
                            &mut pending_rel,
                            &mut pending_abs,
                            &mut virtual_screen,
                            &mut metrics_fn,
                        )?;
                    }
                    let (acc_x, acc_y) = pending_rel.unwrap_or((0, 0));
                    pending_rel = Some((acc_x.saturating_add(*dx), acc_y.saturating_add(*dy)));
                }
                InputEvent::MouseMoveAbsolute { x, y } => {
                    if pending_rel.is_some() {
                        flush_moves(
                            &mut inputs,
                            &mut pending_rel,
                            &mut pending_abs,
                            &mut virtual_screen,
                            &mut metrics_fn,
                        )?;
                    }
                    pending_abs = Some((*x, *y));
                }
                InputEvent::MouseButton { button, state: btn } => {
                    flush_moves(
                        &mut inputs,
                        &mut pending_rel,
                        &mut pending_abs,
                        &mut virtual_screen,
                        &mut metrics_fn,
                    )?;
                    let idx = inputs.len();
                    inputs.push(mouse_button_input(*button, *btn));
                    changes.push(
                        idx,
                        StateChange::Mouse {
                            button: *button,
                            state: *btn,
                        },
                    );
                    if needs_sim {
                        let held_buttons =
                            sim_buttons.get_or_insert_with(|| state.pressed_mouse_buttons.clone());
                        if *btn == ButtonState::Pressed {
                            held_buttons.insert(*button);
                        } else {
                            held_buttons.remove(button);
                        }
                    }
                }
                InputEvent::MouseWheel { delta_y, delta_x } => {
                    if *delta_y != 0 || *delta_x != 0 {
                        flush_moves(
                            &mut inputs,
                            &mut pending_rel,
                            &mut pending_abs,
                            &mut virtual_screen,
                            &mut metrics_fn,
                        )?;
                    }
                    if *delta_y != 0 {
                        inputs.push(INPUT {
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
                        });
                    }
                    if *delta_x != 0 {
                        inputs.push(INPUT {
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
                        });
                    }
                }
                InputEvent::Keyboard {
                    scan_code,
                    is_extended,
                    is_down,
                } => {
                    flush_moves(
                        &mut inputs,
                        &mut pending_rel,
                        &mut pending_abs,
                        &mut virtual_screen,
                        &mut metrics_fn,
                    )?;
                    validate_scancode(*scan_code)?;
                    let pressed_ref = sim_keys.as_ref().unwrap_or(&state.pressed_keys);
                    if *is_down {
                        if !pressed_ref.contains(&(*scan_code, *is_extended))
                            && pressed_ref.len() >= MAX_PRESSED_KEYS
                        {
                            return Err(InputError::InvalidParameters(format!(
                                "Превышен лимит одновременно зажатых клавиш ({MAX_PRESSED_KEYS})"
                            )));
                        }
                        if would_form_ctrl_alt_del(pressed_ref, *scan_code, *is_extended) {
                            return Err(InputError::InvalidParameters("Ctrl+Alt+Del".into()));
                        }
                    }
                    let idx = inputs.len();
                    inputs.push(keyboard_input(*scan_code, *is_extended, *is_down));
                    changes.push(
                        idx,
                        StateChange::Key {
                            scan_code: *scan_code,
                            is_extended: *is_extended,
                            is_down: *is_down,
                        },
                    );
                    if needs_sim {
                        let held_keys = sim_keys.get_or_insert_with(|| state.pressed_keys.clone());
                        if *is_down {
                            held_keys.insert((*scan_code, *is_extended));
                        } else {
                            held_keys.remove(&(*scan_code, *is_extended));
                        }
                    }
                }
                InputEvent::Snapshot(desired) => {
                    flush_moves(
                        &mut inputs,
                        &mut pending_rel,
                        &mut pending_abs,
                        &mut virtual_screen,
                        &mut metrics_fn,
                    )?;
                    validate_snapshot(desired)?;
                    let held_keys = sim_keys.get_or_insert_with(|| state.pressed_keys.clone());
                    let held_buttons =
                        sim_buttons.get_or_insert_with(|| state.pressed_mouse_buttons.clone());
                    let mut current = HeldInput::default();
                    for &(scan_code, is_extended) in held_keys.iter() {
                        current.apply(&InputEvent::keyboard(scan_code, true, is_extended));
                    }
                    for &button in held_buttons.iter() {
                        current.apply(&InputEvent::MouseButton {
                            button,
                            state: ButtonState::Pressed,
                        });
                    }
                    current.changes(desired, |diff_event| match diff_event {
                        InputEvent::Keyboard {
                            scan_code,
                            is_extended,
                            is_down,
                        } => {
                            let idx = inputs.len();
                            inputs.push(keyboard_input(scan_code, is_extended, is_down));
                            changes.push(
                                idx,
                                StateChange::Key {
                                    scan_code,
                                    is_extended,
                                    is_down,
                                },
                            );
                            if is_down {
                                held_keys.insert((scan_code, is_extended));
                            } else {
                                held_keys.remove(&(scan_code, is_extended));
                            }
                        }
                        InputEvent::MouseButton {
                            button,
                            state: btn_state,
                        } => {
                            let idx = inputs.len();
                            inputs.push(mouse_button_input(button, btn_state));
                            changes.push(
                                idx,
                                StateChange::Mouse {
                                    button,
                                    state: btn_state,
                                },
                            );
                            if btn_state == ButtonState::Pressed {
                                held_buttons.insert(button);
                            } else {
                                held_buttons.remove(&button);
                            }
                        }
                        _ => {}
                    });
                }
            }
        }

        flush_moves(
            &mut inputs,
            &mut pending_rel,
            &mut pending_abs,
            &mut virtual_screen,
            &mut metrics_fn,
        )?;

        if inputs.is_empty() {
            return Ok(());
        }

        let slice = inputs.as_slice();
        let result = send_fn(slice);
        apply_send_result(&mut state, &changes, slice.len(), &result);
        result
    }

    fn send(&self, inputs: &[INPUT]) -> Result<(), InputError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let expected = u32::try_from(inputs.len()).map_err(|_| {
            InputError::InvalidParameters("Слишком большой пакет событий ввода".into())
        })?;
        let cb_size = i32::try_from(std::mem::size_of::<INPUT>()).map_err(|_| {
            InputError::InvalidParameters("Некорректный размер структуры INPUT".into())
        })?;
        // SAFETY: SetLastError only clears the calling thread's error slot before SendInput.
        unsafe { SetLastError(WIN32_ERROR(0)) };
        // SAFETY: the initialized INPUT slice stays live for this synchronous call.
        let sent = unsafe { SendInput(inputs, cb_size) };
        if sent != expected {
            // SAFETY: read the calling thread error immediately after SendInput.
            let err = unsafe { GetLastError() };
            return Err(InputError::SendInputFailed {
                sent,
                expected,
                error_code: err.0,
            });
        }
        Ok(())
    }

    /// Гарантированный сброс всех зажатых клавиш и кнопок мыши при обрыве соединения или завершении сессии
    pub fn release_all(&self) {
        if let Err(err) = self.try_release_all() {
            let state = self.state.lock();
            log_release_error(
                &err,
                state.pressed_keys.len(),
                state.pressed_mouse_buttons.len(),
            );
        }
    }

    /// Сброс всех зажатых клавиш и кнопок мыши с возвратом ошибки отправки.
    pub fn try_release_all(&self) -> Result<(), InputError> {
        self.release_with(|inputs| self.send(inputs))
    }

    fn release_with(
        &self,
        mut send: impl FnMut(&[INPUT]) -> Result<(), InputError>,
    ) -> Result<(), InputError> {
        let mut state = self.state.lock();
        let total = state.pressed_mouse_buttons.len() + state.pressed_keys.len();
        if total == 0 {
            return Ok(());
        }

        let mut inputs = InputBuf::new(total);
        let mut changes = ChangeBuf::Empty;
        for &button in &state.pressed_mouse_buttons {
            let idx = inputs.len();
            inputs.push(mouse_button_input(button, ButtonState::Released));
            changes.push(
                idx,
                StateChange::Mouse {
                    button,
                    state: ButtonState::Released,
                },
            );
        }
        for &(scan_code, is_extended) in &state.pressed_keys {
            let idx = inputs.len();
            inputs.push(keyboard_input(scan_code, is_extended, false));
            changes.push(
                idx,
                StateChange::Key {
                    scan_code,
                    is_extended,
                    is_down: false,
                },
            );
        }

        let slice = inputs.as_slice();
        let result = send(slice);
        apply_send_result(&mut state, &changes, slice.len(), &result);
        result
    }
}

impl Default for WindowsInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        if let Err(err) = self.try_release_all() {
            let state = self.state.get_mut();
            log_release_error(
                &err,
                state.pressed_keys.len(),
                state.pressed_mouse_buttons.len(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn fail_send(inputs: &[INPUT]) -> Result<(), InputError> {
        Err(InputError::SendInputFailed {
            sent: 0,
            expected: inputs.len() as u32,
            error_code: 5,
        })
    }

    fn ok_send(_inputs: &[INPUT]) -> Result<(), InputError> {
        Ok(())
    }

    fn apply_mock_os(os: &mut (HashSet<(u16, bool)>, HashSet<MouseButton>), inputs: &[INPUT]) {
        let (os_keys, os_buttons) = os;
        for input in inputs {
            if input.r#type == INPUT_KEYBOARD {
                // SAFETY: the INPUT_KEYBOARD discriminant selects the initialized ki member.
                let ki = unsafe { input.Anonymous.ki };
                let ext = ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY);
                if ki.dwFlags.contains(KEYEVENTF_KEYUP) {
                    os_keys.remove(&(ki.wScan, ext));
                } else {
                    os_keys.insert((ki.wScan, ext));
                }
            } else if input.r#type == INPUT_MOUSE {
                // SAFETY: the INPUT_MOUSE discriminant selects the initialized mi member.
                let mi = unsafe { input.Anonymous.mi };
                if mi.dwFlags.contains(MOUSEEVENTF_LEFTDOWN) {
                    os_buttons.insert(MouseButton::Left);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_LEFTUP) {
                    os_buttons.remove(&MouseButton::Left);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_RIGHTDOWN) {
                    os_buttons.insert(MouseButton::Right);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_RIGHTUP) {
                    os_buttons.remove(&MouseButton::Right);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_MIDDLEDOWN) {
                    os_buttons.insert(MouseButton::Middle);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_MIDDLEUP) {
                    os_buttons.remove(&MouseButton::Middle);
                }
                if mi.dwFlags.contains(MOUSEEVENTF_XDOWN) {
                    if mi.mouseData == XBUTTON1 {
                        os_buttons.insert(MouseButton::X1);
                    } else if mi.mouseData == XBUTTON2 {
                        os_buttons.insert(MouseButton::X2);
                    }
                }
                if mi.dwFlags.contains(MOUSEEVENTF_XUP) {
                    if mi.mouseData == XBUTTON1 {
                        os_buttons.remove(&MouseButton::X1);
                    } else if mi.mouseData == XBUTTON2 {
                        os_buttons.remove(&MouseButton::X2);
                    }
                }
            }
        }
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
                        assert_eq!(inputs.len(), 1);
                        assert_eq!(inputs[0].r#type, INPUT_KEYBOARD);
                        // SAFETY: the INPUT_KEYBOARD discriminant selects the initialized ki member.
                        let ki = unsafe { inputs[0].Anonymous.ki };
                        assert_eq!(ki.wVk, VIRTUAL_KEY(0));
                        assert_eq!(ki.wScan, scan);
                        assert_eq!(ki.dwExtraInfo, REMOTE_WARD_KEYBOARD_TAG);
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
    fn snapshot_sends_single_batch_of_differences() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        let mut held = HeldInput::default();
        held.apply(&InputEvent::keyboard(29, true, true));
        held.apply(&InputEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        });
        let mut calls = 0usize;
        let mut total_inputs = 0usize;
        for state in [held.clone(), held, HeldInput::default()] {
            injector
                .inject_with_sender(&InputEvent::Snapshot(state), |inputs| {
                    calls += 1;
                    total_inputs += inputs.len();
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(calls, 2);
        assert_eq!(total_inputs, 4);
        assert!(injector.pressed_keys().is_empty() && injector.pressed_mouse_buttons().is_empty());
    }

    #[test]
    fn release_retries_only_tracked_inputs_and_batches_syscall() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        injector
            .inject_batch_with(
                &[
                    InputEvent::keyboard(30, true, false),
                    InputEvent::keyboard(31, true, false),
                    InputEvent::MouseButton {
                        button: MouseButton::Right,
                        state: ButtonState::Pressed,
                    },
                ],
                Instant::now(),
                || VirtualScreenBounds::new(0, 0, 1920, 1080),
                ok_send,
            )
            .unwrap();

        assert!(injector.release_with(fail_send).is_err());
        assert_eq!(injector.pressed_keys().len(), 2);
        assert_eq!(injector.pressed_mouse_buttons().len(), 1);

        let mut calls = 0usize;
        let mut partial_len = 0usize;
        let err = injector
            .release_with(|inputs| {
                calls += 1;
                partial_len = inputs.len();
                Err(InputError::SendInputFailed {
                    sent: 1,
                    expected: inputs.len() as u32,
                    error_code: 5,
                })
            })
            .unwrap_err();
        assert!(matches!(err, InputError::SendInputFailed { sent: 1, .. }));
        assert_eq!(calls, 1);
        assert_eq!(partial_len, 3);
        assert_eq!(
            injector.pressed_keys().len() + injector.pressed_mouse_buttons().len(),
            2
        );

        let mut final_len = 0usize;
        injector
            .release_with(|inputs| {
                final_len = inputs.len();
                Ok(())
            })
            .unwrap();
        assert_eq!(final_len, 2);
        injector
            .release_with(|_| panic!("redundant release"))
            .unwrap();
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

        assert!(injector.inject_with_sender(&key_press, fail_send).is_err());
        assert!(!injector.is_key_pressed(0x11, false));
        assert!(injector
            .inject_with_sender(&mouse_press, fail_send)
            .is_err());
        assert!(!injector.is_mouse_button_pressed(MouseButton::Left));

        assert!(injector.inject_with_sender(&key_press, ok_send).is_ok());
        assert!(injector.is_key_pressed(0x11, false));
        assert!(injector.inject_with_sender(&mouse_press, ok_send).is_ok());
        assert!(injector.is_mouse_button_pressed(MouseButton::Left));

        assert!(injector
            .inject_with_sender(&key_release, fail_send)
            .is_err());
        assert!(injector.is_key_pressed(0x11, false));
        assert!(injector
            .inject_with_sender(&mouse_release, fail_send)
            .is_err());
        assert!(injector.is_mouse_button_pressed(MouseButton::Left));

        assert!(injector.inject_with_sender(&key_release, ok_send).is_ok());
        assert!(!injector.is_key_pressed(0x11, false));
        assert!(injector.inject_with_sender(&mouse_release, ok_send).is_ok());
        assert!(!injector.is_mouse_button_pressed(MouseButton::Left));
    }

    #[test]
    fn test_scancode_validation_and_pressed_keys_cap() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        for bad_sc in [0u16, 0x80, 0x9E, 0xE0, 0xE1, 0xFF, 0x100, 0xFFFF] {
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
        injector.release_with(ok_send).unwrap();
    }

    #[test]
    fn batch_coalesces_moves_preserves_order_and_skips_zero_delta() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        let mut captured = Vec::new();
        let mut send_calls = 0usize;

        let events = [
            InputEvent::MouseMoveRelative { dx: 10, dy: -4 },
            InputEvent::MouseMoveRelative { dx: -10, dy: 4 },
            InputEvent::MouseMoveRelative { dx: 5, dy: 3 },
            InputEvent::MouseMoveRelative { dx: 7, dy: -1 },
            InputEvent::Keyboard {
                scan_code: 0x11,
                is_extended: false,
                is_down: true,
            },
            InputEvent::MouseMoveAbsolute { x: 10, y: 20 },
            InputEvent::MouseMoveAbsolute { x: 960, y: 540 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            InputEvent::MouseMoveRelative { dx: 0, dy: 0 },
            InputEvent::Keyboard {
                scan_code: 0x11,
                is_extended: false,
                is_down: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Released,
            },
        ];

        injector
            .inject_batch_with(
                &events,
                Instant::now(),
                || VirtualScreenBounds::new(0, 0, 1920, 1080),
                |inputs| {
                    send_calls += 1;
                    captured.extend_from_slice(inputs);
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(send_calls, 1);
        assert_eq!(captured.len(), 6);

        // SAFETY: test asserts r#type before reading the matching union field.
        unsafe {
            assert_eq!(captured[0].r#type, INPUT_MOUSE);
            assert_eq!(captured[0].Anonymous.mi.dx, 12);
            assert_eq!(captured[0].Anonymous.mi.dy, 2);
            assert_eq!(captured[0].Anonymous.mi.dwFlags, MOUSEEVENTF_MOVE);

            assert_eq!(captured[1].r#type, INPUT_KEYBOARD);
            assert_eq!(captured[1].Anonymous.ki.wScan, 0x11);
            assert!(!captured[1].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));

            assert_eq!(captured[2].r#type, INPUT_MOUSE);
            assert!(captured[2]
                .Anonymous
                .mi
                .dwFlags
                .contains(MOUSEEVENTF_ABSOLUTE));
            assert_eq!(captured[2].Anonymous.mi.dx, 32785);
            assert_eq!(captured[2].Anonymous.mi.dy, 32798);

            assert_eq!(captured[3].r#type, INPUT_MOUSE);
            assert_eq!(captured[3].Anonymous.mi.dwFlags, MOUSEEVENTF_LEFTDOWN);

            assert_eq!(captured[4].r#type, INPUT_KEYBOARD);
            assert_eq!(captured[4].Anonymous.ki.wScan, 0x11);
            assert!(captured[4].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));

            assert_eq!(captured[5].r#type, INPUT_MOUSE);
            assert_eq!(captured[5].Anonymous.mi.dwFlags, MOUSEEVENTF_LEFTUP);
        }

        let mut zero_calls = 0usize;
        injector
            .inject_with_sender(&InputEvent::MouseMoveRelative { dx: 0, dy: 0 }, |_| {
                zero_calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(zero_calls, 0);
    }

    #[test]
    fn batch_partial_send_tracks_only_accepted_events() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        let events = [
            InputEvent::keyboard(0x1E, true, false),
            InputEvent::MouseMoveRelative { dx: 4, dy: 4 },
            InputEvent::keyboard(0x30, true, false),
            InputEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
        ];

        let err = injector
            .inject_batch_with(
                &events,
                Instant::now(),
                || VirtualScreenBounds::new(0, 0, 1920, 1080),
                |inputs| {
                    assert_eq!(inputs.len(), 4);
                    Err(InputError::SendInputFailed {
                        sent: 2,
                        expected: 4,
                        error_code: 5,
                    })
                },
            )
            .unwrap_err();

        assert!(matches!(err, InputError::SendInputFailed { sent: 2, .. }));
        assert!(injector.is_key_pressed(0x1E, false));
        assert!(!injector.is_key_pressed(0x30, false));
        assert!(injector.pressed_mouse_buttons().is_empty());

        injector.release_with(ok_send).unwrap();
    }

    #[test]
    fn virtual_screen_cache_avoids_hot_path_queries_and_invalidates() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        let mut metrics_calls = 0usize;
        let t0 = Instant::now();
        let moves: Vec<InputEvent> = (0..1000)
            .map(|i| InputEvent::MouseMoveAbsolute {
                x: (i * 3) % 1920,
                y: (i * 2) % 1080,
            })
            .collect();

        let mut send_calls = 0usize;
        injector
            .inject_batch_with(
                &moves,
                t0,
                || {
                    metrics_calls += 1;
                    VirtualScreenBounds::new(0, 0, 1920, 1080)
                },
                |inputs| {
                    send_calls += 1;
                    assert_eq!(inputs.len(), 1);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(metrics_calls, 1);
        assert_eq!(send_calls, 1);

        injector
            .inject_batch_with(
                &[InputEvent::MouseMoveAbsolute { x: 100, y: 100 }],
                t0 + Duration::from_millis(100),
                || {
                    metrics_calls += 1;
                    VirtualScreenBounds::new(0, 0, 1920, 1080)
                },
                ok_send,
            )
            .unwrap();
        assert_eq!(metrics_calls, 1);

        injector.update_region(-1920, 0, 1920, 1080);
        injector
            .inject_batch_with(
                &[InputEvent::MouseMoveAbsolute { x: 100, y: 100 }],
                t0 + Duration::from_millis(150),
                || {
                    metrics_calls += 1;
                    VirtualScreenBounds::new(-1920, 0, 3840, 1080)
                },
                ok_send,
            )
            .unwrap();
        assert_eq!(metrics_calls, 2);

        injector
            .inject_batch_with(
                &[InputEvent::MouseMoveAbsolute { x: 200, y: 200 }],
                t0 + Duration::from_millis(150) + VIRTUAL_SCREEN_CACHE_TTL,
                || {
                    metrics_calls += 1;
                    VirtualScreenBounds::new(-1920, 0, 3840, 1080)
                },
                ok_send,
            )
            .unwrap();
        assert_eq!(metrics_calls, 3);
    }

    #[test]
    fn invalid_virtual_screen_size_is_rejected_without_send() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);
        for (w, h) in [(0, 1080), (1920, 0), (-1, 1080), (1920, -10)] {
            let mut sent = false;
            let err = injector
                .inject_batch_with(
                    &[InputEvent::MouseMoveAbsolute { x: 10, y: 20 }],
                    Instant::now(),
                    || VirtualScreenBounds::new(0, 0, w, h),
                    |_| {
                        sent = true;
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(matches!(err, InputError::InvalidParameters(_)));
            assert!(!sent);
        }
    }

    #[test]
    fn snapshot_validation_blocks_invalid_states_before_send() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        let mut bad_scan = HeldInput::default();
        bad_scan.apply(&InputEvent::keyboard(0xE0, true, false));
        let mut bad_break = HeldInput::default();
        bad_break.apply(&InputEvent::keyboard(0x81, true, false));
        let mut over_snapshot_cap = HeldInput::default();
        for sc in 1u16..=(core_protocol::MAX_SNAPSHOT_HELD_KEYS as u16 + 1) {
            over_snapshot_cap.apply(&InputEvent::keyboard(sc, true, false));
        }
        let mut too_many = HeldInput::default();
        for sc in 1u16..=(MAX_PRESSED_KEYS as u16 + 1) {
            too_many.apply(&InputEvent::keyboard(sc, true, false));
        }
        let mut cad = HeldInput::default();
        cad.apply(&InputEvent::keyboard(0x1D, true, false));
        cad.apply(&InputEvent::keyboard(0x38, true, true));
        cad.apply(&InputEvent::keyboard(0x53, true, true));

        for invalid in [bad_scan, bad_break, over_snapshot_cap, too_many, cad] {
            let mut sent = false;
            let err = injector
                .inject_with_sender(&InputEvent::Snapshot(invalid), |_| {
                    sent = true;
                    Ok(())
                })
                .unwrap_err();
            assert!(matches!(err, InputError::InvalidParameters(_)));
            assert!(!sent);
        }
        assert!(injector.pressed_keys().is_empty());
    }

    #[test]
    fn ctrl_alt_del_is_blocked_in_any_order_and_in_batch() {
        let injector = WindowsInputInjector::with_dimensions(1920, 1080);

        let orders = [
            [
                InputEvent::keyboard(0x1D, true, false),
                InputEvent::keyboard(0x38, true, false),
                InputEvent::keyboard(0x53, true, true),
            ],
            [
                InputEvent::keyboard(0x53, true, true),
                InputEvent::keyboard(0x1D, true, true),
                InputEvent::keyboard(0x38, true, false),
            ],
            [
                InputEvent::keyboard(0x53, true, true),
                InputEvent::keyboard(0x38, true, true),
                InputEvent::keyboard(0x1D, true, false),
            ],
        ];

        for seq in orders {
            assert!(injector.inject_with_sender(&seq[0], ok_send).is_ok());
            assert!(injector.inject_with_sender(&seq[1], ok_send).is_ok());
            let err = injector.inject_with_sender(&seq[2], ok_send).unwrap_err();
            assert!(matches!(err, InputError::InvalidParameters(_)));
            injector.release_with(ok_send).unwrap();

            let mut sent = false;
            let err = injector
                .inject_batch_with(
                    &seq,
                    Instant::now(),
                    || VirtualScreenBounds::new(0, 0, 1920, 1080),
                    |_| {
                        sent = true;
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(matches!(err, InputError::InvalidParameters(_)));
            assert!(!sent);
        }
    }

    #[test]
    fn concurrent_inject_and_release_stay_serialized_with_mock_os() {
        let injector = Arc::new(WindowsInputInjector::with_dimensions(1920, 1080));
        let mock_os = Arc::new(Mutex::new((
            HashSet::<(u16, bool)>::new(),
            HashSet::<MouseButton>::new(),
        )));
        let barrier = Arc::new(Barrier::new(5));
        let mut handles = Vec::new();

        for tid in 0..3usize {
            let inj = Arc::clone(&injector);
            let os = Arc::clone(&mock_os);
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                for iter in 0..300usize {
                    let sc = (1 + ((tid * 13 + iter) % 70)) as u16;
                    let down = (iter % 3) != 2;
                    let event = InputEvent::keyboard(sc, down, false);
                    let _ = inj.inject_with_sender(&event, |inputs| {
                        let mut guard = os.lock();
                        apply_mock_os(&mut guard, inputs);
                        Ok(())
                    });
                    if iter % 5 == 0 {
                        let btn = if tid % 2 == 0 {
                            MouseButton::Left
                        } else {
                            MouseButton::Right
                        };
                        let state = if iter % 10 == 0 {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        };
                        let _ = inj.inject_with_sender(
                            &InputEvent::MouseButton { button: btn, state },
                            |inputs| {
                                let mut guard = os.lock();
                                apply_mock_os(&mut guard, inputs);
                                Ok(())
                            },
                        );
                    }
                    assert!(os.lock().0.len() <= MAX_PRESSED_KEYS);
                }
            }));
        }

        {
            let inj = Arc::clone(&injector);
            let os = Arc::clone(&mock_os);
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                for iter in 0..100usize {
                    let mut snap = HeldInput::default();
                    if iter % 2 == 0 {
                        snap.apply(&InputEvent::keyboard(0x1E, true, false));
                        snap.apply(&InputEvent::MouseButton {
                            button: MouseButton::Middle,
                            state: ButtonState::Pressed,
                        });
                    }
                    let _ = inj.inject_with_sender(&InputEvent::Snapshot(snap), |inputs| {
                        let mut guard = os.lock();
                        apply_mock_os(&mut guard, inputs);
                        Ok(())
                    });
                }
            }));
        }

        {
            let inj = Arc::clone(&injector);
            let os = Arc::clone(&mock_os);
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                for _ in 0..200usize {
                    inj.release_with(|inputs| {
                        let mut guard = os.lock();
                        apply_mock_os(&mut guard, inputs);
                        Ok(())
                    })
                    .unwrap();
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        {
            let guard = mock_os.lock();
            assert_eq!(injector.pressed_keys(), guard.0);
            assert_eq!(injector.pressed_mouse_buttons(), guard.1);
        }

        injector
            .release_with(|inputs| {
                let mut guard = mock_os.lock();
                apply_mock_os(&mut guard, inputs);
                Ok(())
            })
            .unwrap();

        let guard = mock_os.lock();
        assert!(guard.0.is_empty());
        assert!(guard.1.is_empty());
        assert!(injector.pressed_keys().is_empty());
        assert!(injector.pressed_mouse_buttons().is_empty());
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
        injector.update_region(500, 300, 0, 1080);
        assert_eq!(injector.region_snapshot(), (-1920, 0, 1920, 1200));
        injector.update_region(500, 300, 1920, 0);
        assert_eq!(injector.region_snapshot(), (-1920, 0, 1920, 1200));
        injector.update_dimensions(2560, 1440);
        assert_eq!(injector.region_snapshot(), (-1920, 0, 2560, 1440));
    }
}
