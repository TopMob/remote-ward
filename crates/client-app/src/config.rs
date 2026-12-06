//! # Persistent Application Configuration
//!
//! Сохранение и загрузка настроек лаунчера (история IP, пресеты, кодеки) в `remote_ward_config.json`.

use core_protocol::VideoCodec;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

fn default_true() -> bool {
    true
}

fn default_cas() -> f32 {
    0.55
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AppConfig {
    pub last_host_ip: String,
    pub recent_ips: Vec<String>,
    pub quality_preset: String,
    pub target_fps: u32,
    pub bitrate_mbps: u32,
    pub preferred_codec: VideoCodec,
    pub is_host_mode: bool,
    #[serde(default = "default_cas")]
    pub cas_sharpening: f32,
    #[serde(default = "default_true")]
    pub fastsync_tearing: bool,
    #[serde(default)]
    pub selected_monitor: u32,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub auth_token: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            last_host_ip: "192.168.1.4".to_string(),
            recent_ips: vec!["192.168.1.4".to_string(), "127.0.0.1".to_string()],
            quality_preset: "Ultra (45 Mbps, 60 FPS)".to_string(),
            target_fps: 60,
            bitrate_mbps: 45,
            preferred_codec: VideoCodec::H264,
            is_host_mode: false,
            cas_sharpening: default_cas(),
            fastsync_tearing: true,
            selected_monitor: 0,
            audio_enabled: true,
            auth_token: 0,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        PathBuf::from("remote_ward_config.json")
    }

    /// Приводит числовые параметры конфигурации к допустимым безопасным диапазонам.
    pub fn sanitize(&mut self) {
        self.bitrate_mbps = self.bitrate_mbps.clamp(5, 100);
        self.target_fps = self.target_fps.clamp(30, 144);
        self.cas_sharpening = if self.cas_sharpening.is_finite() {
            self.cas_sharpening.clamp(0.0, 1.0)
        } else {
            default_cas()
        };
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        let mut config = Self::load_from_path(&path);

        if let Ok(env_raw) = std::env::var("REMOTE_WARD_TOKEN") {
            if let Some(env_token) = host_server::HostConfig::parse_auth_token_str(&env_raw) {
                config.auth_token = env_token;
                return config;
            }
            tracing::warn!("Игнорируется некорректное или нулевое значение REMOTE_WARD_TOKEN");
        }

        if config.auth_token == 0 {
            config.auth_token = host_server::HostConfig::resolve_auth_token();
            if config.auth_token != 0 {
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

    pub fn save(&self) {
        let path = Self::config_path();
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
        assert_eq!(cfg.bitrate_mbps, 5);
        assert_eq!(cfg.target_fps, 30);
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

        let loaded = AppConfig::load_from_path(&cfg_path);
        assert_eq!(loaded.bitrate_mbps, 100);
        assert_eq!(loaded.target_fps, 144);
        assert_eq!(loaded.cas_sharpening, 1.0);

        loaded.save_to_path(&cfg_path);
        assert!(cfg_path.exists());
        assert!(!tmp_path.exists());

        let reloaded = AppConfig::load_from_path(&cfg_path);
        assert_eq!(reloaded.bitrate_mbps, 100);
        assert_eq!(reloaded.target_fps, 144);
        assert_eq!(reloaded.cas_sharpening, 1.0);
        assert_eq!(reloaded.auth_token, 42);

        let _ = fs::remove_dir_all(&dir);
    }
}
