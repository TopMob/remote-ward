//! # Persistent Application Configuration
//!
//! Сохранение и загрузка настроек лаунчера (история IP, пресеты, кодеки) в `remote_ward_config.json`.

use core_protocol::VideoCodec;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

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

#[derive(Serialize, Deserialize, Clone, Debug)]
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

impl AppConfig {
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

    /// Приводит числовые параметры конфигурации к допустимым безопасным диапазонам.
    pub fn sanitize(&mut self) {
        self.stream.sanitize();
        for profile in self.profiles.values_mut() {
            profile.sanitize();
        }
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
        let prior = self.autostart_host;
        self.autostart_host = enabled;
        self.save();
        let observed = fs::read_to_string(Self::config_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .map(|saved| saved.autostart_host);
        if observed == Some(enabled) {
            Ok(())
        } else {
            self.autostart_host = prior;
            Err("Не удалось сохранить настройку запуска хоста")
        }
    }

    pub fn save(&self) {
        if let Err(error) = self.save_to_path(&Self::config_path()) {
            tracing::error!(%error, "Не удалось сохранить настройки");
        }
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
        next.save_to_path(&Self::config_path())?;
        self.wake_macs = next.wake_macs;
        Ok(())
    }

    fn save_to_path(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        host_server::credentials::write_config(path, &bytes)
    }

    pub fn record_ip(&mut self, ip: &str) {
        let ip = ip.trim().to_string();
        if ip.is_empty() {
            return;
        }
        self.last_host_ip = ip.clone();
        self.recent_ips.retain(|x| x != &ip);
        self.recent_ips.insert(0, ip);
        if self.recent_ips.len() > 10 {
            self.recent_ips.truncate(10);
        }
        self.save();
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
        let tmp_path = dir.join("remote_ward_config.json.tmp");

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
        assert!(!tmp_path.exists());

        let reloaded = AppConfig::load_from_path(&cfg_path).unwrap();
        assert!(reloaded.stream.auto_codec);
        assert_eq!(reloaded.stream.stream_size, core_protocol::StreamSize::P540);
        assert_eq!(reloaded.stream.bitrate_mbps, 100);
        assert_eq!(reloaded.stream.target_fps, 144);
        assert_eq!(reloaded.cas_sharpening, 1.0);
        assert_eq!(reloaded.host_auth_token, 42);

        let _ = fs::remove_dir_all(&dir);
    }
}
