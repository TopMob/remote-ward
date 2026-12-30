/// Проверка на адреса CGNAT / overlay VPN диапазона 100.64.0.0/10 (включая Tailscale)
pub fn is_cgnat_overlay_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

/// Проверка на виртуальные / VPN / служебные IPv4-адреса, которые не являются физическим LAN NIC
pub fn is_vpn_or_special_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    // 198.18.0.0/15 — Fake-IP диапазон TUN-адаптеров Clash / FlClashX / Sing-Box
    let is_benchmark_fake_ip = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    is_benchmark_fake_ip
        || is_cgnat_overlay_ipv4(ip)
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

fn select_local_ipv4<F>(mut probe: F) -> Option<std::net::IpAddr>
where
    F: FnMut(&str) -> Option<std::net::Ipv4Addr>,
{
    // Три непересекающиеся RFC 1918 цели: основной шлюз LAN выигрывает по большинству,
    // минуя публичные маршруты VPN (198.18.0.0/15) и узкие виртуальные подсети (Hyper-V 192.168.240.0/20)
    const LAN_PROBE_TARGETS: [&str; 3] =
        ["10.255.255.254:80", "172.31.255.254:80", "192.168.0.1:80"];

    let mut private_counts: Vec<(std::net::Ipv4Addr, usize)> = Vec::with_capacity(3);
    let mut non_vpn_fallback: Option<std::net::Ipv4Addr> = None;

    for target in LAN_PROBE_TARGETS {
        if let Some(ip) = probe(target) {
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

    probe("8.8.8.8:80")
        .filter(|&ip| !is_vpn_or_special_ipv4(ip))
        .map(std::net::IpAddr::V4)
}

/// Определение реального локального LAN IPv4-адреса в обход VPN TUN-маршрутов (например, FlClashX 198.18.0.1)
pub fn get_local_ip() -> Option<std::net::IpAddr> {
    select_local_ipv4(probe_udp_local_ip)
}

fn select_vpn_ipv4<F>(mut probe: F) -> Option<std::net::IpAddr>
where
    F: FnMut(&str) -> Option<std::net::Ipv4Addr>,
{
    const VPN_PROBE_TARGETS: [&str; 2] = ["100.100.100.100:80", "100.64.0.1:80"];
    for target in VPN_PROBE_TARGETS {
        if let Some(ip) = probe(target) {
            if is_cgnat_overlay_ipv4(ip) && !ip.is_unspecified() {
                return Some(std::net::IpAddr::V4(ip));
            }
        }
    }
    None
}

/// Определение локального overlay VPN IPv4-адреса (Tailscale 100.64.0.0/10) без отправки сетевых пакетов
pub fn get_vpn_ip() -> Option<std::net::IpAddr> {
    select_vpn_ipv4(probe_udp_local_ip)
}

#[cfg(windows)]
mod win_sock {
    use std::os::windows::io::{AsRawSocket, AsSocket};

    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    const SIO_UDP_NETRESET: u32 = 0x9800_000F;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_TCLASS: i32 = 39;
    const SOCKET_ERROR: i32 = -1;

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const core::ffi::c_void,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut core::ffi::c_void,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
            lp_completion_routine: *const core::ffi::c_void,
        ) -> i32;

        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    }

    fn disable_udp_ioctl<S: AsSocket>(socket: &S, ioctl_code: u32) -> std::io::Result<()> {
        let new_behavior: i32 = 0; // FALSE: отключаем сброс UDP-сокета по ICMP ошибкам
        let mut bytes_returned: u32 = 0;
        let raw_socket = socket.as_socket().as_raw_socket() as usize;

        // SAFETY: `raw_socket` получен из валидного `BorrowedSocket<'_>` через `AsSocket`;
        // `new_behavior` (`i32` / Win32 `BOOL`) и `bytes_returned` (`u32` / Win32 `DWORD`) —
        // корректные стековые буферы, удовлетворяющие контракту `WSAIoctl`.
        let rc = unsafe {
            WSAIoctl(
                raw_socket,
                ioctl_code,
                (&raw const new_behavior).cast::<core::ffi::c_void>(),
                core::mem::size_of::<i32>() as u32,
                core::ptr::null_mut(),
                0,
                &mut bytes_returned,
                core::ptr::null_mut(),
                core::ptr::null(),
            )
        };
        if rc == SOCKET_ERROR {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn disable_udp_connreset<S: AsSocket>(socket: &S) -> std::io::Result<()> {
        disable_udp_ioctl(socket, SIO_UDP_CONNRESET)
    }

    pub fn disable_udp_netreset<S: AsSocket>(socket: &S) -> std::io::Result<()> {
        disable_udp_ioctl(socket, SIO_UDP_NETRESET)
    }

    pub fn set_ipv6_tclass<S: AsSocket>(socket: &S, tclass: u32) -> std::io::Result<()> {
        let value = tclass as i32;
        let raw_socket = socket.as_socket().as_raw_socket() as usize;

        // SAFETY: `raw_socket` получен из валидного `BorrowedSocket<'_>`;
        // `value` — стековый `i32` длиной `size_of::<i32>()`, удовлетворяющий `setsockopt(IPV6_TCLASS)`.
        let rc = unsafe {
            setsockopt(
                raw_socket,
                IPPROTO_IPV6,
                IPV6_TCLASS,
                (&raw const value).cast::<u8>(),
                core::mem::size_of::<i32>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// DSCP 34 (AF41 = 0x22 << 2 = 0x88), mapping bulk video to Wi-Fi WMM AC_VI instead of AC_VO.
pub const VIDEO_DSCP_TOS: u32 = 0x88;

/// Низкоуровневая оптимизация любого Windows UDP-сокета (`SIO_UDP_CONNRESET`, `SIO_UDP_NETRESET`, буферы до 4 МБ, DSCP/TCLASS)
#[cfg(windows)]
pub fn optimize_udp_socket_raw<S: std::os::windows::io::AsSocket>(socket: &S) {
    if let Err(e) = win_sock::disable_udp_connreset(socket) {
        tracing::debug!("Не удалось отключить SIO_UDP_CONNRESET: {:?}", e);
    } else {
        tracing::trace!("Отключен SIO_UDP_CONNRESET на UDP-сокете");
    }

    if let Err(e) = win_sock::disable_udp_netreset(socket) {
        tracing::debug!("Не удалось отключить SIO_UDP_NETRESET: {:?}", e);
    } else {
        tracing::trace!("Отключен SIO_UDP_NETRESET на UDP-сокете");
    }

    let sock_ref = socket2::SockRef::from(socket);

    // 1. Запрашиваем системный буфер приема ядра Windows до 4 МБ и логируем фактически выданный размер
    const BUFFER_SIZE: usize = 4 * 1024 * 1024;
    if let Err(e) = sock_ref.set_recv_buffer_size(BUFFER_SIZE) {
        tracing::debug!("Не удалось установить SO_RCVBUF 4MB: {:?}", e);
    } else {
        let actual = sock_ref.recv_buffer_size().ok();
        tracing::trace!(
            requested = BUFFER_SIZE,
            actual = ?actual,
            "Запрошен SO_RCVBUF"
        );
    }

    // 2. Запрашиваем буфер отправки ядра Windows до 4 МБ и логируем фактически выданный размер
    if let Err(e) = sock_ref.set_send_buffer_size(BUFFER_SIZE) {
        tracing::debug!("Не удалось установить SO_SNDBUF 4MB: {:?}", e);
    } else {
        let actual = sock_ref.send_buffer_size().ok();
        tracing::trace!(
            requested = BUFFER_SIZE,
            actual = ?actual,
            "Запрошен SO_SNDBUF"
        );
    }

    // 3. Пробуем выставить DSCP 34 (AF41, 0x88) через IP_TOS (IPv4) или IPV6_TCLASS (IPv6).
    // Windows 10/11 по умолчанию может игнорировать пользовательский DSCP без политики или qWAVE.
    let is_ipv6 = sock_ref.local_addr().is_ok_and(|addr| addr.is_ipv6());
    let tos_result = if is_ipv6 {
        win_sock::set_ipv6_tclass(socket, VIDEO_DSCP_TOS)
    } else {
        sock_ref.set_tos(VIDEO_DSCP_TOS)
    };
    if let Err(e) = tos_result {
        tracing::debug!(
            is_ipv6,
            "QoS/TOS не поддерживается или ограничен групповой политикой Windows: {:?}",
            e
        );
    } else {
        tracing::trace!(
            is_ipv6,
            dscp_tos = VIDEO_DSCP_TOS,
            "Вызов установки DSCP/TCLASS принят сокетом (приоритет WMM зависит от политики Windows/сети)"
        );
    }
}

/// Низкоуровневая оптимизация UDP-сокетов Windows для стриминга сверхнизкой задержки
pub fn optimize_udp_socket(socket: &tokio::net::UdpSocket) {
    #[cfg(windows)]
    optimize_udp_socket_raw(socket);
    #[cfg(not(windows))]
    let _ = socket;
}

/// Низкоуровневая оптимизация синхронного `std::net::UdpSocket` для стриминга сверхнизкой задержки
pub fn optimize_std_udp_socket(socket: &std::net::UdpSocket) {
    #[cfg(windows)]
    optimize_udp_socket_raw(socket);
    #[cfg(not(windows))]
    let _ = socket;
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

    #[test]
    fn test_select_local_ipv4_filters_8_8_8_8_vpn_fallback() {
        // Only VPN / special addresses available -> must return None
        let only_vpn = select_local_ipv4(|target| match target {
            "8.8.8.8:80" => Some(Ipv4Addr::new(198, 18, 0, 1)),
            _ => Some(Ipv4Addr::new(100, 64, 1, 2)),
        });
        assert_eq!(only_vpn, None);

        // LAN probes return VPN/special, but 8.8.8.8 returns real public/non-VPN IP -> allowed
        let public_fallback = select_local_ipv4(|target| match target {
            "8.8.8.8:80" => Some(Ipv4Addr::new(203, 0, 113, 10)),
            _ => Some(Ipv4Addr::new(198, 18, 0, 1)),
        });
        assert_eq!(
            public_fallback,
            Some(std::net::IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)))
        );
    }

    #[test]
    fn test_is_cgnat_overlay_ipv4() {
        assert!(!is_cgnat_overlay_ipv4(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(is_cgnat_overlay_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_cgnat_overlay_ipv4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_cgnat_overlay_ipv4(Ipv4Addr::new(100, 128, 0, 1)));
        assert!(!is_cgnat_overlay_ipv4(Ipv4Addr::new(192, 168, 1, 4)));
        assert!(!is_cgnat_overlay_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
    }

    #[test]
    fn test_select_vpn_ipv4() {
        // Tailscale MagicDNS probe returns Tailscale NIC IP
        let tailscale_ip = select_vpn_ipv4(|target| match target {
            "100.100.100.100:80" => Some(Ipv4Addr::new(100, 88, 12, 34)),
            _ => None,
        });
        assert_eq!(
            tailscale_ip,
            Some(std::net::IpAddr::V4(Ipv4Addr::new(100, 88, 12, 34)))
        );

        // LAN NIC IP is rejected
        let lan_only = select_vpn_ipv4(|_| Some(Ipv4Addr::new(192, 168, 1, 10)));
        assert_eq!(lan_only, None);

        // Clash fake-IP is rejected
        let clash_only = select_vpn_ipv4(|_| Some(Ipv4Addr::new(198, 18, 0, 1)));
        assert_eq!(clash_only, None);

        // Fallback to 100.64.0.1:80 when MagicDNS probe returns non-overlay/None
        let fallback_ip = select_vpn_ipv4(|target| match target {
            "100.100.100.100:80" => Some(Ipv4Addr::new(192, 168, 1, 10)),
            "100.64.0.1:80" => Some(Ipv4Addr::new(100, 72, 5, 9)),
            _ => None,
        });
        assert_eq!(
            fallback_ip,
            Some(std::net::IpAddr::V4(Ipv4Addr::new(100, 72, 5, 9)))
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_optimize_std_udp_socket_disables_sio_udp_connreset() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        optimize_std_udp_socket(&sock);
        sock.set_read_timeout(Some(std::time::Duration::from_millis(30)))
            .unwrap();

        // Bind and immediately drop a peer socket so its port is closed (triggers ICMP Port Unreachable)
        let closed_peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_peer.local_addr().unwrap();
        drop(closed_peer);

        sock.send_to(b"ping", closed_addr).unwrap();
        let mut buf = [0u8; 32];
        let err = sock.recv_from(&mut buf).unwrap_err();
        assert_ne!(
            err.kind(),
            std::io::ErrorKind::ConnectionReset,
            "SIO_UDP_CONNRESET must be disabled on Windows UDP sockets"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_optimize_udp_socket_raw_supports_ipv6_and_netreset() {
        let sock = std::net::UdpSocket::bind("[::1]:0").unwrap();
        win_sock::disable_udp_netreset(&sock).expect("SIO_UDP_NETRESET should succeed");
        optimize_udp_socket_raw(&sock);
        let sock_ref = socket2::SockRef::from(&sock);
        assert!(sock_ref.recv_buffer_size().unwrap() >= 64 * 1024);
        assert!(sock_ref.send_buffer_size().unwrap() >= 64 * 1024);
    }
}
