//! # Persistent Application Configuration
//!
//! Сохранение и загрузка настроек лаунчера (история IP, пресеты, кодеки) в `remote_ward_config.json`.

use core_protocol::VideoCodec;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use winit::keyboard::{KeyCode, ModifiersState};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub key: KeyCode,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Binding {
    pub fn new(key: KeyCode, mods: ModifiersState) -> Self {
        Self {
            key,
            ctrl: mods.control_key(),
            shift: mods.shift_key(),
            alt: mods.alt_key(),
        }
    }

    pub fn label(self) -> String {
        let mut label = String::new();
        if self.ctrl {
            label.push_str("Ctrl+");
        }
        if self.shift {
            label.push_str("Shift+");
        }
        if self.alt {
            label.push_str("Alt+");
        }
        label.push_str(
            format!("{:?}", self.key)
                .trim_start_matches("Key")
                .trim_start_matches("Digit"),
        );
        label
    }

    pub fn valid(self) -> bool {
        use KeyCode::*;
        !matches!(
            self.key,
            Escape
                | ControlLeft
                | ControlRight
                | ShiftLeft
                | ShiftRight
                | AltLeft
                | AltRight
                | SuperLeft
                | SuperRight
                | Pause
        ) && !(self.ctrl && self.alt && self.key == Delete)
            && crate::input_mapper::keycode_to_scancode(self.key).is_some()
    }
}

fn default_bind() -> String {
    "0.0.0.0".into()
}
fn default_true() -> bool {
    true
}

fn default_cas() -> f32 {
    0.55
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StreamProfile {
    pub quality_preset: String,
    #[serde(default)]
    pub stream_size: core_protocol::StreamSize,
    pub target_fps: u32,
    pub bitrate_mbps: u32,
    // Existing profiles keep the user's explicit codec selection.
    #[serde(default)]
    pub auto_codec: bool,
    pub preferred_codec: VideoCodec,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub mic_auto_enable: bool,
    #[serde(default)]
    pub adaptive_resolution: bool,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self {
            quality_preset: "Ultra (45 Mbps, 60 FPS)".to_string(),
            stream_size: core_protocol::StreamSize::Native,
            target_fps: 60,
            bitrate_mbps: 45,
            auto_codec: true,
            preferred_codec: VideoCodec::H264,
            audio_enabled: true,
            mic_auto_enable: false,
            adaptive_resolution: false,
        }
    }
}
impl StreamProfile {
    fn sanitize(&mut self) {
        self.bitrate_mbps = core_protocol::video_kbps(self.bitrate_mbps) / 1000;
        self.target_fps = self
            .target_fps
            .clamp(core_protocol::MIN_FPS, core_protocol::MAX_FPS);
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AppConfig {
    #[serde(default)]
    pub menu_binding: Option<Binding>,
    #[serde(default)]
    pub monitor_binding: Option<Binding>,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub clipboard_files: bool,
    #[serde(default)]
    pub file_transfer: bool,
    #[serde(default)]
    pub menu_key: usize,
    #[serde(default)]
    pub monitor_key: usize,
    pub last_host_ip: String,
    pub recent_ips: Vec<String>,
    #[serde(flatten)]
    pub stream: StreamProfile,
    #[serde(default)]
    pub profiles: std::collections::BTreeMap<String, StreamProfile>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub wake_macs: std::collections::BTreeMap<String, [u8; 6]>,
    pub is_host_mode: bool,
    #[serde(default)]
    pub autostart_host: bool,
    #[serde(default = "default_cas")]
    pub cas_sharpening: f32,
    #[serde(default = "default_true")]
    pub fastsync_tearing: bool,
    #[serde(default)]
    pub selected_monitor: u32,
    #[serde(default)]
    #[serde(alias = "auth_token", with = "host_server::credentials")]
    pub host_auth_token: u64,
    #[serde(default)]
    #[serde(with = "host_server::credentials")]
    pub client_tokens: std::collections::BTreeMap<String, u64>,
    #[serde(default = "default_bind")]
    pub bind_address: String,
    #[serde(default = "core_protocol::default_video_port")]
    pub host_video_port: u16,
    #[serde(default)]
    pub stun: bool,
    #[serde(default = "default_true")]
    pub lan_discovery: bool,
    #[serde(default)]
    pub minimize_on_privacy_loss: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            last_host_ip: String::new(),
            recent_ips: vec![],
            stream: StreamProfile::default(),
            profiles: Default::default(),
            wake_macs: Default::default(),
            is_host_mode: false,
            autostart_host: false,
            cas_sharpening: default_cas(),
            fastsync_tearing: true,
            selected_monitor: 0,
            clipboard: false,
            clipboard_files: false,
            file_transfer: false,
            menu_binding: None,
            monitor_binding: None,
            menu_key: 0,
            monitor_key: 0,
            host_auth_token: 0,
            client_tokens: Default::default(),
            bind_address: default_bind(),
            host_video_port: core_protocol::default_video_port(),
            stun: false,
            lan_discovery: true,
            minimize_on_privacy_loss: false,
        }
    }
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("menu_binding", &self.menu_binding)
            .field("monitor_binding", &self.monitor_binding)
            .field("clipboard", &self.clipboard)
            .field("clipboard_files", &self.clipboard_files)
            .field("file_transfer", &self.file_transfer)
            .field("last_host_ip", &self.last_host_ip)
            .field("recent_ips_count", &self.recent_ips.len())
            .field("stream", &self.stream)
            .field("profiles_count", &self.profiles.len())
            .field("wake_macs_count", &self.wake_macs.len())
            .field("is_host_mode", &self.is_host_mode)
            .field("autostart_host", &self.autostart_host)
            .field("cas_sharpening", &self.cas_sharpening)
            .field("fastsync_tearing", &self.fastsync_tearing)
            .field("selected_monitor", &self.selected_monitor)
            .field("host_auth_token_set", &(self.host_auth_token != 0))
            .field("client_tokens_count", &self.client_tokens.len())
            .field("bind_address", &self.bind_address)
            .field("host_video_port", &self.host_video_port)
            .field("stun", &self.stun)
            .field("lan_discovery", &self.lan_discovery)
            .field("minimize_on_privacy_loss", &self.minimize_on_privacy_loss)
            .finish()
    }
}

fn normalize_map_keys<T>(map: &mut std::collections::BTreeMap<String, T>) {
    let entries = std::mem::take(map);
    let mut mixed = Vec::new();
    for (key, value) in entries {
        let lower = key.to_ascii_lowercase();
        if key == lower {
            map.insert(lower, value);
        } else {
            mixed.push((lower, value));
        }
    }
    for (lower, value) in mixed {
        map.entry(lower).or_insert(value);
    }
}

const SAVE_DEBOUNCE: Duration = Duration::from_millis(350);

type SaveCallback<T> = dyn Fn(&T) -> anyhow::Result<()> + Send + Sync + 'static;

struct WriterState<T> {
    pending: Option<T>,
    deadline: Option<Instant>,
    sync_queue: VecDeque<(T, mpsc::SyncSender<anyhow::Result<()>>)>,
    flush_waiters: Vec<mpsc::SyncSender<()>>,
    busy: bool,
}

impl<T> Default for WriterState<T> {
    fn default() -> Self {
        Self {
            pending: None,
            deadline: None,
            sync_queue: VecDeque::new(),
            flush_waiters: Vec::new(),
            busy: false,
        }
    }
}

struct ConfigWriter<T: Send + 'static> {
    shared: std::sync::Arc<(Mutex<WriterState<T>>, Condvar)>,
    debounce: Duration,
    fallback: std::sync::Arc<SaveCallback<T>>,
    spawned: bool,
}

impl<T: Send + 'static> ConfigWriter<T> {
    fn new(
        debounce: Duration,
        write_fn: impl Fn(&T) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let shared = std::sync::Arc::new((Mutex::new(WriterState::default()), Condvar::new()));
        let fallback: std::sync::Arc<SaveCallback<T>> = std::sync::Arc::new(write_fn);
        let worker_shared = std::sync::Arc::clone(&shared);
        let worker_write = std::sync::Arc::clone(&fallback);
        let spawned = std::thread::Builder::new()
            .name("config-writer".into())
            .spawn(move || Self::run(worker_shared, worker_write))
            .is_ok();
        Self {
            shared,
            debounce,
            fallback,
            spawned,
        }
    }

    fn run(
        shared: std::sync::Arc<(Mutex<WriterState<T>>, Condvar)>,
        write_fn: std::sync::Arc<SaveCallback<T>>,
    ) {
        let (lock, cvar) = &*shared;
        loop {
            enum Work<T> {
                Sync(T, mpsc::SyncSender<anyhow::Result<()>>),
                Debounced(T),
            }

            let work = {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some((value, tx)) = state.sync_queue.pop_front() {
                        state.busy = true;
                        break Work::Sync(value, tx);
                    }
                    if let Some(deadline) = state.deadline {
                        let now = Instant::now();
                        if !state.flush_waiters.is_empty() || now >= deadline {
                            state.deadline = None;
                            if let Some(value) = state.pending.take() {
                                state.busy = true;
                                break Work::Debounced(value);
                            }
                        } else {
                            let wait = deadline.saturating_duration_since(now);
                            let (next, _) = cvar
                                .wait_timeout(state, wait)
                                .unwrap_or_else(|e| e.into_inner());
                            state = next;
                            continue;
                        }
                    } else if let Some(value) = state.pending.take() {
                        state.busy = true;
                        break Work::Debounced(value);
                    }
                    if !state.flush_waiters.is_empty() {
                        let waiters = std::mem::take(&mut state.flush_waiters);
                        drop(state);
                        for tx in waiters {
                            let _ = tx.send(());
                        }
                        state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            };

            match work {
                Work::Sync(value, tx) => {
                    let result = write_fn(&value);
                    {
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        state.busy = false;
                    }
                    let _ = tx.send(result);
                }
                Work::Debounced(value) => {
                    if let Err(error) = write_fn(&value) {
                        tracing::error!(%error, "Не удалось сохранить настройки");
                    }
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    state.busy = false;
                }
            }
        }
    }

    fn enqueue(&self, value: T) {
        if !self.spawned {
            if let Err(error) = (self.fallback)(&value) {
                tracing::error!(%error, "Не удалось сохранить настройки");
            }
            return;
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = Some(value);
        state.deadline = Some(Instant::now() + self.debounce);
        cvar.notify_one();
    }

    fn save_now(&self, value: T) -> anyhow::Result<()> {
        if !self.spawned {
            return (self.fallback)(&value);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.pending = None;
            state.deadline = None;
            state.sync_queue.push_back((value, tx));
            cvar.notify_one();
        }
        rx.recv()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Поток сохранения настроек завершился")))
    }

    fn flush(&self) {
        if !self.spawned {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.is_none() && state.sync_queue.is_empty() && !state.busy {
                return;
            }
            state.deadline = None;
            state.flush_waiters.push(tx);
            cvar.notify_one();
        }
        let _ = rx.recv();
    }
}

static CONFIG_WRITER: OnceLock<ConfigWriter<AppConfig>> = OnceLock::new();

fn global_writer() -> &'static ConfigWriter<AppConfig> {
    CONFIG_WRITER.get_or_init(|| {
        ConfigWriter::new(SAVE_DEBOUNCE, |cfg: &AppConfig| {
            cfg.save_to_path(&AppConfig::config_path())
        })
    })
}

pub(crate) fn flush_pending_saves() {
    if let Some(writer) = CONFIG_WRITER.get() {
        writer.flush();
    }
}

impl AppConfig {
    pub fn client_token(&self, endpoint: &str) -> Option<u64> {
        self.client_tokens
            .get(&endpoint.to_ascii_lowercase())
            .copied()
    }
    pub fn set_client_token(&mut self, endpoint: &str, token: u64) {
        self.client_tokens
            .insert(endpoint.to_ascii_lowercase(), token);
    }
    pub fn profile(&self, endpoint: &str) -> &StreamProfile {
        self.profiles
            .get(&endpoint.to_ascii_lowercase())
            .unwrap_or(&self.stream)
    }
    pub fn profile_mut(&mut self, endpoint: &str) -> &mut StreamProfile {
        self.profiles
            .get_mut(&endpoint.to_ascii_lowercase())
            .unwrap_or(&mut self.stream)
    }

    pub const MONITOR_KEYS: &[winit::keyboard::KeyCode] = &[
        winit::keyboard::KeyCode::F8,
        winit::keyboard::KeyCode::F1,
        winit::keyboard::KeyCode::F2,
        winit::keyboard::KeyCode::F3,
        winit::keyboard::KeyCode::F4,
        winit::keyboard::KeyCode::F5,
        winit::keyboard::KeyCode::F6,
        winit::keyboard::KeyCode::F7,
        winit::keyboard::KeyCode::F9,
        winit::keyboard::KeyCode::F10,
        winit::keyboard::KeyCode::F11,
        winit::keyboard::KeyCode::F12,
    ];
    pub fn monitor(&self) -> Binding {
        let keys = Self::MONITOR_KEYS;
        self.monitor_binding
            .filter(|b| b.valid())
            .unwrap_or_else(|| {
                Binding::new(
                    keys.get(self.monitor_key).copied().unwrap_or(keys[0]),
                    ModifiersState::empty(),
                )
            })
    }
    pub const MENU_KEYS: &[winit::keyboard::KeyCode] = &[
        winit::keyboard::KeyCode::KeyO,
        winit::keyboard::KeyCode::KeyA,
        winit::keyboard::KeyCode::KeyB,
        winit::keyboard::KeyCode::KeyC,
        winit::keyboard::KeyCode::KeyD,
        winit::keyboard::KeyCode::KeyE,
        winit::keyboard::KeyCode::KeyF,
        winit::keyboard::KeyCode::KeyG,
        winit::keyboard::KeyCode::KeyH,
        winit::keyboard::KeyCode::KeyI,
        winit::keyboard::KeyCode::KeyJ,
        winit::keyboard::KeyCode::KeyK,
        winit::keyboard::KeyCode::KeyL,
        winit::keyboard::KeyCode::KeyM,
        winit::keyboard::KeyCode::KeyN,
        winit::keyboard::KeyCode::KeyP,
        winit::keyboard::KeyCode::KeyQ,
        winit::keyboard::KeyCode::KeyR,
        winit::keyboard::KeyCode::KeyS,
        winit::keyboard::KeyCode::KeyT,
        winit::keyboard::KeyCode::KeyU,
        winit::keyboard::KeyCode::KeyV,
        winit::keyboard::KeyCode::KeyW,
        winit::keyboard::KeyCode::KeyX,
        winit::keyboard::KeyCode::KeyY,
        winit::keyboard::KeyCode::KeyZ,
    ];
    pub fn menu(&self) -> Binding {
        let keys = Self::MENU_KEYS;
        self.menu_binding.filter(|b| b.valid()).unwrap_or_else(|| {
            Binding::new(
                keys.get(self.menu_key).copied().unwrap_or(keys[0]),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
            )
        })
    }
    pub fn config_path() -> PathBuf {
        host_server::HostConfig::config_path()
    }

    /// Приводит числовые параметры и ключи конфигурации к допустимым безопасным значениям.
    pub fn sanitize(&mut self) {
        normalize_map_keys(&mut self.profiles);
        normalize_map_keys(&mut self.client_tokens);
        self.stream.sanitize();
        for profile in self.profiles.values_mut() {
            profile.sanitize();
        }
        let mut deduped = Vec::with_capacity(self.recent_ips.len());
        for raw in self.recent_ips.drain(..) {
            if let Some(norm) = crate::launcher::normalize_endpoint(&raw) {
                if !deduped.iter().any(|existing| existing == &norm) {
                    deduped.push(norm);
                }
            }
        }
        deduped.truncate(10);
        self.recent_ips = deduped;
        self.cas_sharpening = if self.cas_sharpening.is_finite() {
            self.cas_sharpening.clamp(0.0, 1.0)
        } else {
            default_cas()
        };
    }

    pub fn load() -> anyhow::Result<Self> {
        let path = Self::config_path();
        let legacy = std::path::Path::new("remote_ward_config.json");
        let mut config = if path.try_exists()? {
            let text = fs::read_to_string(&path)?;
            host_server::credentials::migrate(&path, &text)?;
            Self::load_from_path(&path)?
        } else if legacy.try_exists()? {
            let mut config = Self::load_from_path(legacy)?;
            config.host_auth_token = 0;
            config
        } else {
            Self::default()
        };
        if config.host_auth_token == 0 {
            config.host_auth_token = host_server::HostConfig::new_auth_token();
            config.save_to_path(&path)?;
        }
        Ok(config)
    }

    // An override belongs to the running process, never to the saved settings.
    pub(crate) fn active_host_token(&self) -> u64 {
        host_server::HostConfig::env_auth_token().unwrap_or(self.host_auth_token)
    }

    fn load_from_path(path: &std::path::Path) -> anyhow::Result<Self> {
        let mut config: Self = serde_json::from_str(&fs::read_to_string(path)?)?;
        config.sanitize();
        Ok(config)
    }

    pub(crate) fn set_autostart_host(&mut self, enabled: bool) -> Result<(), &'static str> {
        let mut next = self.clone();
        next.autostart_host = enabled;
        match global_writer().save_now(next) {
            Ok(()) => {
                self.autostart_host = enabled;
                Ok(())
            }
            Err(error) => {
                tracing::error!(%error, "Не удалось сохранить настройку запуска хоста");
                Err("Не удалось сохранить настройку запуска хоста")
            }
        }
    }

    pub fn save(&self) {
        global_writer().enqueue(self.clone());
    }

    pub(crate) fn set_wake_mac(
        &mut self,
        target: &str,
        mac: Option<[u8; 6]>,
    ) -> anyhow::Result<()> {
        let mut next = self.clone();
        if let Some(mac) = mac {
            next.wake_macs.insert(target.to_owned(), mac);
        } else {
            next.wake_macs.remove(target);
        }
        global_writer().save_now(next.clone())?;
        self.wake_macs = next.wake_macs;
        Ok(())
    }

    fn save_to_path(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        host_server::credentials::write_config(path, &bytes)
    }

    pub fn record_ip_unsaved(&mut self, ip: &str) {
        let Some(norm) = crate::launcher::normalize_endpoint(ip) else {
            return;
        };
        self.last_host_ip = norm.clone();
        self.recent_ips.retain(|x| x != &norm);
        self.recent_ips.insert(0, norm);
        if self.recent_ips.len() > 10 {
            self.recent_ips.truncate(10);
        }
    }

    pub fn record_ip(&mut self, ip: &str) {
        let before_last = self.last_host_ip.clone();
        let before_recent = self.recent_ips.clone();
        self.record_ip_unsaved(ip);
        if self.last_host_ip != before_last || self.recent_ips != before_recent {
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use host_server::HostConfig;

    #[test]
    fn parse_auth_token_matches_host_parser() {
        assert_eq!(
            HostConfig::parse_auth_token_str("1234567890123456"),
            Some(0x1234_5678_9012_3456)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("0xdeadbeef"),
            Some(0xdeadbeef)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("0X1234ABCD"),
            Some(0x1234_ABCD)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("9876543210"),
            Some(9876543210)
        );
        assert_eq!(
            HostConfig::parse_auth_token_str("cafe1234"),
            Some(0xcafe_1234)
        );
        assert_eq!(HostConfig::parse_auth_token_str("  42  "), Some(42));
        assert_eq!(HostConfig::parse_auth_token_str("0"), None);
        assert_eq!(HostConfig::parse_auth_token_str("0x0"), None);
        assert_eq!(HostConfig::parse_auth_token_str(""), None);
        assert_eq!(HostConfig::parse_auth_token_str("not-a-token"), None);
    }

    #[test]
    fn sanitize_clamps_extreme_values() {
        let mut cfg = AppConfig {
            stream: StreamProfile {
                bitrate_mbps: 0,
                target_fps: 5,
                ..Default::default()
            },
            cas_sharpening: -1.5,
            ..Default::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.stream.bitrate_mbps, 1);
        assert_eq!(cfg.stream.target_fps, 15);
        assert_eq!(cfg.cas_sharpening, 0.0);

        let mut cfg_high = AppConfig {
            stream: StreamProfile {
                bitrate_mbps: u32::MAX,
                target_fps: 999,
                ..Default::default()
            },
            cas_sharpening: 4.2,
            ..Default::default()
        };
        cfg_high.sanitize();
        assert_eq!(cfg_high.stream.bitrate_mbps, 100);
        assert_eq!(cfg_high.stream.target_fps, 144);
        assert_eq!(cfg_high.cas_sharpening, 1.0);

        let mut cfg_non_finite = AppConfig {
            cas_sharpening: f32::NAN,
            ..Default::default()
        };
        cfg_non_finite.sanitize();
        assert_eq!(cfg_non_finite.cas_sharpening, 0.55);

        let mut cfg_inf = AppConfig {
            cas_sharpening: f32::INFINITY,
            ..Default::default()
        };
        cfg_inf.sanitize();
        assert_eq!(cfg_inf.cas_sharpening, 0.55);
    }

    #[test]
    fn profile_isolated_by_endpoint_and_sanitized() {
        let mut cfg = AppConfig::default();
        cfg.profiles.insert(
            "laptop:48001".into(),
            StreamProfile {
                mic_auto_enable: true,
                adaptive_resolution: true,
                target_fps: 999,
                ..Default::default()
            },
        );
        let mut restored: AppConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        restored.sanitize();
        assert_eq!(restored.profile("LAPTOP:48001").target_fps, 144);
        assert!(restored.profile("laptop:48001").adaptive_resolution);
        assert!(!restored.profile("laptop:49000").mic_auto_enable);
        assert!(!restored.stream.adaptive_resolution);
    }

    #[test]
    fn separate_target_credentials_roundtrip() {
        let mut cfg = AppConfig {
            host_auth_token: 42,
            ..Default::default()
        };
        cfg.client_tokens.insert("host:48001".into(), 123);
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("host:48001"));
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(saved["host_auth_token"]["dpapi_v1"].is_array());
        assert!(saved["client_tokens"]["dpapi_v1"].is_array());
        let loaded: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded.host_auth_token, 42);
        assert_eq!(loaded.client_tokens["host:48001"], 123);
        assert!(!loaded.stun);
    }
    #[test]
    fn legacy_config_does_not_enable_host_autostart() {
        let mut saved = serde_json::to_value(AppConfig::default()).unwrap();
        saved.as_object_mut().unwrap().remove("autostart_host");
        saved
            .as_object_mut()
            .unwrap()
            .remove("minimize_on_privacy_loss");
        let loaded: AppConfig = serde_json::from_value(saved).unwrap();
        assert!(!loaded.autostart_host);
        assert!(!loaded.minimize_on_privacy_loss);
    }

    #[test]
    fn load_from_path_clamps_out_of_range_json_and_atomic_save_cleans_tmp() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rw_cfg_test_{}_{}", std::process::id(), unique));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("remote_ward_config.json");

        let raw_json = r#"{
            "last_host_ip": "10.0.0.2",
            "recent_ips": ["10.0.0.2"],
            "quality_preset": "Custom",
            "target_fps": 1000,
            "bitrate_mbps": 500000,
            "preferred_codec": "H264",
            "is_host_mode": false,
            "cas_sharpening": 2.5,
            "fastsync_tearing": true,
            "selected_monitor": 0,
            "audio_enabled": true,
            "auth_token": 42
        }"#;
        fs::write(&cfg_path, raw_json).unwrap();

        let mut loaded = AppConfig::load_from_path(&cfg_path).unwrap();
        assert!(AppConfig::default().stream.auto_codec);
        assert!(!loaded.stream.auto_codec);
        assert_eq!(loaded.stream.preferred_codec, VideoCodec::H264);
        loaded.stream.auto_codec = true;
        assert_eq!(loaded.stream.stream_size, core_protocol::StreamSize::Native);
        loaded.stream.stream_size = core_protocol::StreamSize::P540;
        assert_eq!(loaded.stream.bitrate_mbps, 100);
        assert_eq!(loaded.stream.target_fps, 144);
        assert_eq!(loaded.cas_sharpening, 1.0);

        loaded.save_to_path(&cfg_path).unwrap();
        assert!(cfg_path.exists());
        let has_tmp = fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        });
        assert!(!has_tmp);

        let reloaded = AppConfig::load_from_path(&cfg_path).unwrap();
        assert!(reloaded.stream.auto_codec);
        assert_eq!(reloaded.stream.stream_size, core_protocol::StreamSize::P540);
        assert_eq!(reloaded.stream.bitrate_mbps, 100);
        assert_eq!(reloaded.stream.target_fps, 144);
        assert_eq!(reloaded.cas_sharpening, 1.0);
        assert_eq!(reloaded.host_auth_token, 42);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_normalizes_token_and_profile_case_and_recent_ips() {
        let mut cfg = AppConfig::default();
        cfg.client_tokens.insert("MyPC:48001".into(), 111);
        cfg.client_tokens.insert("mypc:48001".into(), 222);
        cfg.client_tokens.insert("OtherHost:48001".into(), 333);
        cfg.profiles.insert(
            "MyPC:48001".into(),
            StreamProfile {
                target_fps: 90,
                ..Default::default()
            },
        );
        cfg.profiles.insert(
            "mypc:48001".into(),
            StreamProfile {
                target_fps: 120,
                ..Default::default()
            },
        );
        cfg.recent_ips = vec![
            "192.168.1.4".into(),
            "192.168.1.4:48001".into(),
            "MyPC".into(),
            "mypc:48001".into(),
        ];
        cfg.sanitize();
        assert_eq!(cfg.client_token("MYPC:48001"), Some(222));
        assert_eq!(cfg.client_token("otherhost:48001"), Some(333));
        assert_eq!(cfg.profile("MYPC:48001").target_fps, 120);
        assert_eq!(cfg.recent_ips, vec!["192.168.1.4:48001", "mypc:48001"]);
        cfg.record_ip_unsaved("MYPC:48001");
        assert_eq!(cfg.last_host_ip, "mypc:48001");
        assert_eq!(cfg.recent_ips, vec!["mypc:48001", "192.168.1.4:48001"]);
    }

    #[test]
    fn debug_redacts_secrets_and_writer_coalesces_and_preserves_order() {
        let mut cfg = AppConfig {
            host_auth_token: 0x1122_3344_5566_7788,
            ..Default::default()
        };
        cfg.set_client_token("peer:48001", 0x99aa_bbcc_ddee_ff00);
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("1122334455667788"));
        assert!(!debug.contains("99aabbccddeeff00"));
        assert!(!debug.contains("peer:48001"));

        let written = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&written);
        let writer = ConfigWriter::new(Duration::from_millis(80), move |v: &u32| {
            sink.lock().unwrap().push(*v);
            Ok(())
        });
        for i in 1..=20u32 {
            writer.enqueue(i);
        }
        writer.flush();
        assert_eq!(*written.lock().unwrap(), vec![20]);

        writer.enqueue(100);
        writer.save_now(200).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(*written.lock().unwrap(), vec![20, 200]);

        let failing_last = std::sync::Arc::new(Mutex::new(10u32));
        let last_ref = std::sync::Arc::clone(&failing_last);
        let failing_writer = ConfigWriter::new(Duration::from_millis(20), move |v: &u32| {
            if *v == 99 {
                anyhow::bail!("simulated disk error");
            }
            *last_ref.lock().unwrap() = *v;
            Ok(())
        });
        failing_writer.enqueue(99);
        failing_writer.flush();
        assert_eq!(*failing_last.lock().unwrap(), 10);
    }
}
