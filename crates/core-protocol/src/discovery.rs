//! # LAN Host Discovery Protocol
//!
//! Передача UDP-маяков (Beacons) для автоматического обнаружения хост-серверов Remote-Ward в локальной сети.

use bincode::Options;
use serde::{Deserialize, Serialize};

pub const DISCOVERY_PORT: u16 = 48002;
pub const BEACON_MAGIC: &[u8; 4] = b"RWD1";
pub const MAX_BEACON_PAYLOAD_SIZE: u64 = 2048;
pub const MAX_BEACON_TEXT_CHARS: usize = 128;

fn is_forbidden_beacon_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn validate_beacon_text(text: &str) -> bool {
    text.chars().count() <= MAX_BEACON_TEXT_CHARS && !text.chars().any(is_forbidden_beacon_char)
}

fn is_valid_beacon_ip(ip: std::net::IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_loopback()
        && !matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast())
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("Маяк обнаружения слишком короткий или имеет неверную сигнатуру")]
    InvalidMagic,
    #[error("Ошибка десериализации маяка обнаружения: {0}")]
    Deserialize(#[from] bincode::Error),
    #[error("Некорректные поля маяка обнаружения: {0}")]
    InvalidFields(&'static str),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostBeacon {
    pub server_name: String,
    pub host_ip: String,
    pub control_port: u16,
    pub video_port: u16,
    pub display_width: u32,
    pub display_height: u32,
    pub max_fps: u32,
    pub gpu_name: String,
}

impl HostBeacon {
    pub fn to_bytes(&self) -> Result<Vec<u8>, bincode::Error> {
        let mut bytes = Vec::with_capacity(128);
        bytes.extend_from_slice(BEACON_MAGIC);
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(MAX_BEACON_PAYLOAD_SIZE)
            .serialize_into(&mut bytes, self)?;
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DiscoveryError> {
        if bytes.len() < 4 || &bytes[..4] != BEACON_MAGIC {
            return Err(DiscoveryError::InvalidMagic);
        }
        let body = &bytes[4..];
        if body.len() as u64 > MAX_BEACON_PAYLOAD_SIZE {
            return Err(DiscoveryError::Deserialize(
                bincode::ErrorKind::SizeLimit.into(),
            ));
        }
        let beacon: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .reject_trailing_bytes()
            .with_limit(MAX_BEACON_PAYLOAD_SIZE)
            .deserialize(body)?;
        if beacon.control_port == 0 {
            return Err(DiscoveryError::InvalidFields("control_port == 0"));
        }
        if beacon.video_port == 0 {
            return Err(DiscoveryError::InvalidFields("video_port == 0"));
        }
        let Ok(ip) = beacon.host_ip.parse::<std::net::IpAddr>() else {
            return Err(DiscoveryError::InvalidFields("invalid host_ip"));
        };
        if !is_valid_beacon_ip(ip) {
            return Err(DiscoveryError::InvalidFields("invalid host_ip"));
        }
        if !crate::valid_stream_size(beacon.display_width, beacon.display_height) {
            return Err(DiscoveryError::InvalidFields("invalid display dimensions"));
        }
        if !(crate::MIN_FPS..=crate::MAX_FPS).contains(&beacon.max_fps) {
            return Err(DiscoveryError::InvalidFields("invalid max_fps"));
        }
        if !validate_beacon_text(&beacon.server_name) || !validate_beacon_text(&beacon.gpu_name) {
            return Err(DiscoveryError::InvalidFields("invalid text field"));
        }
        Ok(beacon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_beacon() -> HostBeacon {
        HostBeacon {
            server_name: "desk-host".to_string(),
            host_ip: "192.168.1.42".to_string(),
            control_port: 48001,
            video_port: 48000,
            display_width: 2560,
            display_height: 1440,
            max_fps: 120,
            gpu_name: "RTX 4090".to_string(),
        }
    }

    #[test]
    fn test_host_beacon_validation() {
        let ok_v4 = valid_beacon();
        let bytes = ok_v4.to_bytes().unwrap();
        assert_eq!(HostBeacon::from_bytes(&bytes).unwrap(), ok_v4);

        let mut ok_v6 = valid_beacon();
        ok_v6.host_ip = "fe80::1".to_string();
        assert_eq!(
            HostBeacon::from_bytes(&ok_v6.to_bytes().unwrap()).unwrap(),
            ok_v6
        );

        let mut zero_ctrl = valid_beacon();
        zero_ctrl.control_port = 0;
        assert!(matches!(
            HostBeacon::from_bytes(&zero_ctrl.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("control_port == 0"))
        ));

        let mut zero_vid = valid_beacon();
        zero_vid.video_port = 0;
        assert!(matches!(
            HostBeacon::from_bytes(&zero_vid.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("video_port == 0"))
        ));

        for bad_ip in [
            "",
            "not-an-ip",
            "192.168.1.999",
            "host.local:48001",
            "0.0.0.0",
            "::",
            "255.255.255.255",
            "224.0.0.1",
            "ff02::1",
            "127.0.0.1",
            "::1",
        ] {
            let mut bad = valid_beacon();
            bad.host_ip = bad_ip.to_string();
            assert!(matches!(
                HostBeacon::from_bytes(&bad.to_bytes().unwrap()),
                Err(DiscoveryError::InvalidFields("invalid host_ip"))
            ));
        }

        let mut cyrillic = valid_beacon();
        cyrillic.server_name = "Рабочий-ПК (Дом)".to_string();
        cyrillic.gpu_name = "Графика Intel UHD 620".to_string();
        assert_eq!(
            HostBeacon::from_bytes(&cyrillic.to_bytes().unwrap()).unwrap(),
            cyrillic
        );

        for bad_text in [
            "host\x1b[31m",
            "host\nfake",
            "host\r\n",
            "host\0name",
            "host\u{202E}txt",
            "host\u{2066}iso",
            "host\u{200F}rtl",
        ] {
            let mut bad = valid_beacon();
            bad.server_name = bad_text.to_string();
            assert!(matches!(
                HostBeacon::from_bytes(&bad.to_bytes().unwrap()),
                Err(DiscoveryError::InvalidFields("invalid text field"))
            ));
            let mut bad_gpu = valid_beacon();
            bad_gpu.gpu_name = bad_text.to_string();
            assert!(matches!(
                HostBeacon::from_bytes(&bad_gpu.to_bytes().unwrap()),
                Err(DiscoveryError::InvalidFields("invalid text field"))
            ));
        }

        let mut long_name = valid_beacon();
        long_name.server_name = "П".repeat(MAX_BEACON_TEXT_CHARS + 1);
        assert!(matches!(
            HostBeacon::from_bytes(&long_name.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("invalid text field"))
        ));

        let mut zero_dim = valid_beacon();
        zero_dim.display_width = 0;
        assert!(matches!(
            HostBeacon::from_bytes(&zero_dim.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("invalid display dimensions"))
        ));

        let mut odd_dim = valid_beacon();
        odd_dim.display_height = 1081;
        assert!(matches!(
            HostBeacon::from_bytes(&odd_dim.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("invalid display dimensions"))
        ));

        let mut bad_fps = valid_beacon();
        bad_fps.max_fps = crate::MIN_FPS - 1;
        assert!(matches!(
            HostBeacon::from_bytes(&bad_fps.to_bytes().unwrap()),
            Err(DiscoveryError::InvalidFields("invalid max_fps"))
        ));

        let mut trailing = ok_v4.to_bytes().unwrap();
        trailing.push(0);
        assert!(matches!(
            HostBeacon::from_bytes(&trailing),
            Err(DiscoveryError::Deserialize(_))
        ));

        let mut oversized = valid_beacon();
        oversized.server_name = "a".repeat(MAX_BEACON_PAYLOAD_SIZE as usize);
        assert!(oversized.to_bytes().is_err());
    }
}
