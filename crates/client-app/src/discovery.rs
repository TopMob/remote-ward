//! # LAN Discovery Listener
//!
//! Фоновый прием маяков (UDP Beacons) от хост-серверов в локальной сети.

use core_protocol::{HostBeacon, DISCOVERY_PORT};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_DISCOVERED_HOSTS: usize = 64;
const HOST_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct DiscoveredHost {
    pub beacon: HostBeacon,
    pub sender_addr: SocketAddr,
    pub last_seen: Instant,
}

fn remote_beacon(mut beacon: HostBeacon, sender: SocketAddr) -> Option<HostBeacon> {
    let ip = sender.ip();
    // Привязка без отправки пакетов проверяет все локальные интерфейсы, включая VPN.
    // Проверяем источник UDP, а не имя или заявленный хостом адрес.
    if ip.is_loopback() || ip.is_unspecified() || UdpSocket::bind((ip, 0)).is_ok() {
        return None;
    }
    beacon.host_ip = ip.to_string();
    Some(beacon)
}

fn upsert_discovered_host(
    map: &mut HashMap<String, DiscoveredHost>,
    beacon: HostBeacon,
    sender_addr: SocketAddr,
    now: Instant,
) -> bool {
    map.retain(|_, host| now.duration_since(host.last_seen) < HOST_TTL);

    let key = format!("{}:{}", beacon.host_ip, beacon.control_port);
    if let Some(existing) = map.get_mut(&key) {
        existing.beacon = beacon;
        existing.sender_addr = sender_addr;
        existing.last_seen = now;
        return true;
    }

    if map.len() >= MAX_DISCOVERED_HOSTS {
        return false;
    }

    map.insert(
        key,
        DiscoveredHost {
            beacon,
            sender_addr,
            last_seen: now,
        },
    );
    true
}

pub struct LanDiscovery {
    task: Option<tokio::task::JoinHandle<()>>,
    hosts: Arc<Mutex<HashMap<String, DiscoveredHost>>>,
}

impl LanDiscovery {
    pub fn new() -> Self {
        Self::configured(true)
    }
    pub fn configured(enabled: bool) -> Self {
        let hosts = Arc::new(Mutex::new(HashMap::new()));
        let hosts_clone = Arc::clone(&hosts);

        let task=enabled.then(||tokio::spawn(async move {
            let socket = match socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            ) {
                Ok(s) => {
                    let _ = s.set_reuse_address(true);
                    let _ = s.set_broadcast(true);
                    let _ = s.set_nonblocking(true);
                    let bind_addr = SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT));
                    if let Err(e) = s.bind(&bind_addr.into()) {
                        tracing::warn!(
                            "Не удалось забиндить сокет LAN Discovery на 0.0.0.0:{}: {:?}",
                            DISCOVERY_PORT,
                            e
                        );
                        return;
                    }
                    match tokio::net::UdpSocket::from_std(s.into()) {
                        Ok(sock) => sock,
                        Err(e) => {
                            tracing::warn!("Ошибка конвертации UDP сокета в Tokio: {:?}", e);
                            return;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Ошибка создания сокета LAN Discovery: {:?}", e);
                    return;
                }
            };

            let mut buf = [0u8; 1024];
            loop {
                match socket.recv_from(&mut buf).await {
                    Ok((len, src)) => {
                        if let Ok(beacon) = HostBeacon::from_bytes(&buf[..len]) {
                            let Some(beacon) = remote_beacon(beacon, src) else {
                                continue;
                            };
                            let now = Instant::now();
                            let mut map = hosts_clone.lock();
                            if !upsert_discovered_host(&mut map, beacon, src, now) {
                                tracing::trace!(
                                    "Достигнут лимит LAN Discovery ({} хостов), маяк от {} отброшен",
                                    MAX_DISCOVERED_HOSTS,
                                    src
                                );
                            }
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }));

        Self { hosts, task }
    }

    /// Получить список всех активных хостов (активны за последние 5 секунд)
    pub fn get_active_hosts(&self) -> Vec<DiscoveredHost> {
        let mut map = self.hosts.lock();
        let now = Instant::now();
        map.retain(|_, host| now.duration_since(host.last_seen) < HOST_TTL);
        let mut list: Vec<_> = map.values().cloned().collect();
        list.sort_by(|a, b| a.beacon.server_name.cmp(&b.beacon.server_name));
        list
    }
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
impl Default for LanDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_beacon(ip: &str, port: u16, name: &str) -> HostBeacon {
        HostBeacon {
            server_name: name.to_string(),
            host_ip: ip.to_string(),
            control_port: port,
            video_port: 48000,
            display_width: 1920,
            display_height: 1080,
            max_fps: 60,
            gpu_name: "TestGPU".to_string(),
        }
    }

    #[test]
    fn discovery_ignores_own_beacons_but_keeps_remote_namesakes() {
        let beacon = make_beacon("127.0.0.1", 48001, "same-name");
        for ip in ["127.0.0.1", "0.0.0.0"] {
            let src = format!("{ip}:12345").parse().unwrap();
            assert!(remote_beacon(beacon.clone(), src).is_none());
        }
        if let Some(ip) = core_transport::get_local_ip() {
            assert!(remote_beacon(beacon.clone(), SocketAddr::new(ip, 12345)).is_none());
        }
        let src = "192.0.2.42:12345".parse().unwrap();
        let remote = remote_beacon(beacon, src).unwrap();
        assert_eq!(remote.host_ip, "192.0.2.42");
        assert_eq!(remote.server_name, "same-name");
    }

    #[test]
    fn discovery_enforces_cap_and_prunes_expired() {
        let mut map = HashMap::new();
        let start = Instant::now();

        for i in 0..MAX_DISCOVERED_HOSTS {
            let ip = format!("192.168.1.{}", i + 1);
            let addr: SocketAddr = format!("{ip}:48001").parse().unwrap();
            assert!(upsert_discovered_host(
                &mut map,
                make_beacon(&ip, 48001, "host"),
                addr,
                start,
            ));
        }
        assert_eq!(map.len(), MAX_DISCOVERED_HOSTS);

        // New host while all 64 are fresh must be rejected.
        let overflow_addr: SocketAddr = "10.0.0.1:48001".parse().unwrap();
        assert!(!upsert_discovered_host(
            &mut map,
            make_beacon("10.0.0.1", 48001, "overflow"),
            overflow_addr,
            start + Duration::from_secs(1),
        ));
        assert_eq!(map.len(), MAX_DISCOVERED_HOSTS);

        // Updating an existing host when at cap must still succeed.
        let existing_addr: SocketAddr = "192.168.1.1:48001".parse().unwrap();
        assert!(upsert_discovered_host(
            &mut map,
            make_beacon("192.168.1.1", 48001, "updated"),
            existing_addr,
            start + Duration::from_secs(2),
        ));
        assert_eq!(map.len(), MAX_DISCOVERED_HOSTS);

        // After HOST_TTL expires for the first 63 hosts, new hosts can be inserted again.
        let after_ttl = start + HOST_TTL + Duration::from_millis(1);
        assert!(upsert_discovered_host(
            &mut map,
            make_beacon("10.0.0.2", 48001, "fresh"),
            "10.0.0.2:48001".parse().unwrap(),
            after_ttl,
        ));
        assert_eq!(map.len(), 2);
    }
}
