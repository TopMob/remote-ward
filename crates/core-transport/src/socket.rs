/// Проверка на виртуальные / VPN / служебные IPv4-адреса, которые не являются физическим LAN NIC
pub fn is_vpn_or_special_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    // 198.18.0.0/15 — Fake-IP диапазон TUN-адаптеров Clash / FlClashX / Sing-Box
    let is_benchmark_fake_ip = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    // 100.64.0.0/10 — CGNAT / Tailscale / overlay VPN
    let is_cgnat_overlay = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
    is_benchmark_fake_ip
        || is_cgnat_overlay
        || ip.is_link_local()
        || ip.is_loopback()
        || ip.is_unspecified()
}

fn probe_udp_local_ip(target: &str) -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(target).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(_) => None,
    }
}

/// Определение реального локального LAN IPv4-адреса в обход VPN TUN-маршрутов (например, FlClashX 198.18.0.1)
pub fn get_local_ip() -> Option<std::net::IpAddr> {
    // Три непересекающиеся RFC 1918 цели: основной шлюз LAN выигрывает по большинству,
    // минуя публичные маршруты VPN (198.18.0.0/15) и узкие виртуальные подсети (Hyper-V 192.168.240.0/20)
    const LAN_PROBE_TARGETS: [&str; 3] =
        ["10.255.255.254:80", "172.31.255.254:80", "192.168.0.1:80"];

    let mut private_counts: Vec<(std::net::Ipv4Addr, usize)> = Vec::with_capacity(3);
    let mut non_vpn_fallback: Option<std::net::Ipv4Addr> = None;

    for target in LAN_PROBE_TARGETS {
        if let Some(ip) = probe_udp_local_ip(target) {
            if is_vpn_or_special_ipv4(ip) {
                continue;
            }
            if non_vpn_fallback.is_none() {
                non_vpn_fallback = Some(ip);
            }
            if ip.is_private() {
                if let Some(entry) = private_counts.iter_mut().find(|(addr, _)| *addr == ip) {
                    entry.1 += 1;
                } else {
                    private_counts.push((ip, 1));
                }
            }
        }
    }

    if let Some((best_ip, _)) = private_counts.into_iter().max_by_key(|&(_, count)| count) {
        return Some(std::net::IpAddr::V4(best_ip));
    }

    if let Some(ip) = non_vpn_fallback {
        return Some(std::net::IpAddr::V4(ip));
    }

    probe_udp_local_ip("8.8.8.8:80").map(std::net::IpAddr::V4)
}

/// Низкоуровневая оптимизация UDP-сокетов Windows для стриминга сверхнизкой задержки
pub fn optimize_udp_socket(socket: &tokio::net::UdpSocket) {
    #[cfg(windows)]
    {
        let sock_ref = socket2::SockRef::from(socket);

        // 1. Увеличиваем системный буфер приема ядра Windows до 4 МБ
        // Это предотвращает переполнение буфера и потерю видеопакетов при микро-всплесках I-кадров
        const BUFFER_SIZE: usize = 4 * 1024 * 1024;
        if let Err(e) = sock_ref.set_recv_buffer_size(BUFFER_SIZE) {
            tracing::debug!("Не удалось установить SO_RCVBUF 4MB: {:?}", e);
        } else {
            tracing::trace!("Установлен SO_RCVBUF: 4 МБ");
        }

        // 2. Увеличиваем буфер отправки ядра Windows до 4 МБ
        if let Err(e) = sock_ref.set_send_buffer_size(BUFFER_SIZE) {
            tracing::debug!("Не удалось установить SO_SNDBUF 4MB: {:?}", e);
        } else {
            tracing::trace!("Установлен SO_SNDBUF: 4 МБ");
        }

        // 3. Устанавливаем QoS / DSCP 46 (Expedited Forwarding, 0x2E << 2 = 0xB8)
        // Для Wi-Fi роутеров с поддержкой WMM (802.11e) это помещает видеопакеты в аппаратную очередь AC_VI/AC_VO
        if let Err(e) = sock_ref.set_tos(0xB8) {
            tracing::debug!(
                "QoS/TOS не поддерживается или ограничен групповой политикой Windows: {:?}",
                e
            );
        } else {
            tracing::trace!("Установлен QoS DSCP 46 (Expedited Forwarding) для WMM");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn test_optimize_udp_socket() {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        optimize_udp_socket(&socket);
    }

    #[test]
    fn test_is_vpn_or_special_ipv4() {
        assert!(is_vpn_or_special_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_vpn_or_special_ipv4(Ipv4Addr::new(198, 19, 255, 1)));
        assert!(is_vpn_or_special_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_vpn_or_special_ipv4(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(is_vpn_or_special_ipv4(Ipv4Addr::new(127, 0, 0, 1)));

        assert!(!is_vpn_or_special_ipv4(Ipv4Addr::new(192, 168, 1, 6)));
        assert!(!is_vpn_or_special_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(!is_vpn_or_special_ipv4(Ipv4Addr::new(172, 16, 0, 2)));
    }

    #[test]
    fn test_get_local_ip_avoids_vpn_fake_ip() {
        if let Some(std::net::IpAddr::V4(ip)) = get_local_ip() {
            assert!(
                !is_vpn_or_special_ipv4(ip),
                "get_local_ip() вернул VPN/служебный адрес вместо LAN: {}",
                ip
            );
        }
    }
}
