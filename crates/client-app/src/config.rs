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

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AppConfig {
    #[serde(default)]
    pub menu_binding: Option<Binding>,
    #[serde(default)]
    pub monitor_binding: Option<Binding>,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub menu_key: usize,
    #[serde(default)]
    pub monitor_key: usize,
    pub last_host_ip: String,
    pub recent_ips: Vec<String>,
    pub quality_preset: String,
    #[serde(default)]
    pub stream_size: core_protocol::StreamSize,
    pub target_fps: u32,
    pub bitrate_mbps: u32,
    // Existing profiles keep the user's explicit codec selection.
    #[serde(default)]
    pub auto_codec: bool,
    pub preferred_codec: VideoCodec,
    pub is_host_mode: bool,
    #[serde(default)]
    pub autostart_host: bool,
    #[serde(default = "default_cas")]
    pub cas_sharpening: f32,
    #[serde(default = "default_true")]
    pub fastsync_tearing: bool,
    #[serde(default)]
    pub selected_monitor: u32,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub mic_auto_enable: bool,
    #[serde(default)]
    #[serde(alias = "auth_token")]
    pub host_auth_token: u64,
    #[serde(default)]
    pub client_tokens: std::collections::BTreeMap<String, u64>,
    #[serde(default = "default_bind")]
    pub bind_address: String,
    #[serde(default)]
    pub stun: bool,
    #[serde(default = "default_true")]
    pub lan_discovery: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            last_host_ip: String::new(),
            recent_ips: vec![],
            quality_preset: "Ultra (45 Mbps, 60 FPS)".to_string(),
            stream_size: core_protocol::StreamSize::Native,
            target_fps: 60,
            bitrate_mbps: 45,
            auto_codec: true,
            preferred_codec: VideoCodec::H264,
            is_host_mode: false,
            autostart_host: false,
            cas_sharpening: default_cas(),
            fastsync_tearing: true,
            selected_monitor: 0,
            audio_enabled: true,
            mic_auto_enable: false,
            clipboard: false,
            menu_binding: None,
            monitor_binding: None,
            menu_key: 0,
            monitor_key: 0,
            host_auth_token: 0,
            client_tokens: Default::default(),
            bind_address: default_bind(),
            stun: false,
            lan_discovery: true,
        }
    }
}

impl AppConfig {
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
        self.bitrate_mbps = core_protocol::video_kbps(self.bitrate_mbps) / 1000;
        self.target_fps = self
            .target_fps
            .clamp(core_protocol::MIN_FPS, core_protocol::MAX_FPS);
        self.cas_sharpening = if self.cas_sharpening.is_finite() {
            self.cas_sharpening.clamp(0.0, 1.0)
        } else {
            default_cas()
        };
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        let mut config = if !path.exists()
            && std::path::Path::new("remote_ward_config.json").is_file()
        {
            let mut legacy = Self::load_from_path(std::path::Path::new("remote_ward_config.json"));
            // A legacy token might belong to a remote peer. Generate a fresh host identity.
            legacy.host_auth_token = 0;
            legacy
        } else {
            Self::load_from_path(&path)
        };

        if let Ok(env_raw) = std::env::var("REMOTE_WARD_TOKEN") {
            if let Some(env_token) = host_server::HostConfig::parse_auth_token_str(&env_raw) {
                config.host_auth_token = env_token;
                return config;
            }
            tracing::warn!("Игнорируется некорректное или нулевое значение REMOTE_WARD_TOKEN");
        }

        if config.host_auth_token == 0 {
            config.host_auth_token = host_server::HostConfig::resolve_auth_token();
            if config.host_auth_token != 0 {
                config.save();
            }
        }

        config
    }

    fn load_from_path(path: &std::path::Path) -> Self {
        let mut config = if path.exists() {
            fs::read_to_string(path)
                .ok()
                .and_then(|content| serde_json::from_str::<Self>(&content).ok())
                .unwrap_or_default()
        } else {
            Self::default()
        };
        config.sanitize();
        config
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
        let path = Self::config_path();
        if let Some(dir) = path.parent() {
            if let Err(e) = fs::create_dir_all(dir) {
                tracing::error!(%e,"config directory");
                return;
            }
        }
        self.save_to_path(&path);
    }

    fn save_to_path(&self, path: &std::path::Path) {
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        let tmp_name = format!(
            "{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("remote_ward_config.json")
        );
        let tmp_path = path.with_file_name(tmp_name);
        if let Err(err) = fs::write(&tmp_path, json.as_bytes()) {
            tracing::warn!(
                "Не удалось записать временный файл конфига {:?}: {:?}",
                tmp_path,
                err
            );
            let _ = fs::remove_file(&tmp_path);
            return;
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            if path.exists() {
                let _ = fs::remove_file(path);
                if let Err(retry_err) = fs::rename(&tmp_path, path) {
                    tracing::warn!(
                        "Не удалось атомарно сохранить конфиг {:?}: {:?} (исходная ошибка: {:?})",
                        path,
                        retry_err,
                        err
                    );
                    let _ = fs::remove_file(&tmp_path);
                }
            } else {
                tracing::warn!(
                    "Не удалось переименовать временный конфиг {:?} в {:?}: {:?}",
                    tmp_path,
                    path,
                    err
                );
                let _ = fs::remove_file(&tmp_path);
            }
        }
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
            bitrate_mbps: 0,
            target_fps: 5,
            cas_sharpening: -1.5,
            ..Default::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.bitrate_mbps, 1);
        assert_eq!(cfg.target_fps, 15);
        assert_eq!(cfg.cas_sharpening, 0.0);

        let mut cfg_high = AppConfig {
            bitrate_mbps: u32::MAX,
            target_fps: 999,
            cas_sharpening: 4.2,
            ..Default::default()
        };
        cfg_high.sanitize();
        assert_eq!(cfg_high.bitrate_mbps, 100);
        assert_eq!(cfg_high.target_fps, 144);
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
    fn separate_target_credentials_roundtrip() {
        let mut cfg = AppConfig {
            host_auth_token: 42,
            ..Default::default()
        };
        cfg.client_tokens.insert("host:48001".into(), 123);
        let text = serde_json::to_string(&cfg).unwrap();
        let loaded: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded.host_auth_token, 42);
        assert_eq!(loaded.client_tokens["host:48001"], 123);
        assert!(!loaded.stun);
    }
    #[test]
    fn legacy_config_does_not_enable_host_autostart() {
        let mut saved = serde_json::to_value(AppConfig::default()).unwrap();
        saved.as_object_mut().unwrap().remove("autostart_host");
        let loaded: AppConfig = serde_json::from_value(saved).unwrap();
        assert!(!loaded.autostart_host);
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

        let mut loaded = AppConfig::load_from_path(&cfg_path);
        assert!(AppConfig::default().auto_codec);
        assert!(!loaded.auto_codec);
        assert_eq!(loaded.preferred_codec, VideoCodec::H264);
        loaded.auto_codec = true;
        assert_eq!(loaded.stream_size, core_protocol::StreamSize::Native);
        loaded.stream_size = core_protocol::StreamSize::P540;
        assert_eq!(loaded.bitrate_mbps, 100);
        assert_eq!(loaded.target_fps, 144);
        assert_eq!(loaded.cas_sharpening, 1.0);

        loaded.save_to_path(&cfg_path);
        assert!(cfg_path.exists());
        assert!(!tmp_path.exists());

        let reloaded = AppConfig::load_from_path(&cfg_path);
        assert!(reloaded.auto_codec);
        assert_eq!(reloaded.stream_size, core_protocol::StreamSize::P540);
        assert_eq!(reloaded.bitrate_mbps, 100);
        assert_eq!(reloaded.target_fps, 144);
        assert_eq!(reloaded.cas_sharpening, 1.0);
        assert_eq!(reloaded.host_auth_token, 42);

        let _ = fs::remove_dir_all(&dir);
    }
}
