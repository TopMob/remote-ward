//! # LAN Host Discovery Protocol
//!
//! Передача UDP-маяков (Beacons) для автоматического обнаружения хост-серверов Remote-Ward в локальной сети.

use bincode::Options;
use serde::{Deserialize, Serialize};

pub const DISCOVERY_PORT: u16 = 48002;
pub const BEACON_MAGIC: &[u8; 4] = b"RWD1";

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
        let payload = bincode::serialize(self)?;
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DiscoveryError> {
        if bytes.len() < 4 || &bytes[..4] != BEACON_MAGIC {
            return Err(DiscoveryError::InvalidMagic);
        }
        let beacon: Self = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(2048)
            .deserialize(&bytes[4..])?;
        if beacon.control_port == 0 {
            return Err(DiscoveryError::InvalidFields("control_port == 0"));
        }
        if beacon.video_port == 0 {
            return Err(DiscoveryError::InvalidFields("video_port == 0"));
        }
        if beacon.host_ip.parse::<std::net::IpAddr>().is_err() {
            return Err(DiscoveryError::InvalidFields("invalid host_ip"));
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

        for bad_ip in ["", "not-an-ip", "192.168.1.999", "host.local:48001"] {
            let mut bad = valid_beacon();
            bad.host_ip = bad_ip.to_string();
            assert!(matches!(
                HostBeacon::from_bytes(&bad.to_bytes().unwrap()),
                Err(DiscoveryError::InvalidFields("invalid host_ip"))
            ));
        }
    }
}
