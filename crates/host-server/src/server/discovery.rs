use super::*;
impl RemoteWardHost {
    pub(super) fn discovery(
        &self,
        control_socket: &Arc<UdpSocket>,
        gpu_name: String,
    ) -> (
        [u8; 12],
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ) {
        // Определение публичного адреса хоста через STUN без конкуренции на recv_from(control_socket):
        // задача только отправляет STUN Binding Request, а ответ читает единый цикл control_task
        let (stun_request, stun_tx_id) = core_transport::build_binding_request();
        let use_stun = self.config.stun;
        let stun_task = {
            let stun_socket = Arc::clone(control_socket);
            let public_endpoint_state = Arc::clone(&self.state.public_endpoint);
            let is_running_stun = Arc::clone(&self.state.is_running);
            tokio::spawn(async move {
                if !use_stun {
                    return;
                }
                for &server in core_transport::DEFAULT_STUN_SERVERS {
                    if !is_running_stun.load(Ordering::Relaxed)
                        || public_endpoint_state.read().is_some()
                    {
                        return;
                    }
                    if let Ok(mut addrs) = tokio::net::lookup_host(server).await {
                        if let Some(server_addr) = addrs.find(|a| a.is_ipv4()) {
                            let _ = stun_socket.send_to(&stun_request, server_addr).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    if public_endpoint_state.read().is_some() {
                        return;
                    }
                }
                if public_endpoint_state.read().is_none() {
                    tracing::info!(
                        "[WAN NAT] Публичный STUN-адрес не определен (активен режим локальной сети LAN)"
                    );
                }
            })
        };

        // Фоновая рассылка UDP-маяков (LAN Discovery) для мгновенного обнаружения лаунчером клиента
        let lan_discovery = self.config.lan_discovery;
        let bind_ip = self.config.bind_ip;
        let discovery_task = {
            let is_running_discovery = Arc::clone(&self.state.is_running);
            let control_port = self.config.control_port;
            let video_port = self.config.video_port;
            let fps = self.config.fps;
            let display_w_atomic = Arc::clone(&self.state.display_width);
            let display_h_atomic = Arc::clone(&self.state.display_height);
            let gpu_name_beacon = gpu_name.clone();

            tokio::spawn(async move {
                if !lan_discovery {
                    return;
                }
                let broadcast_sock = match tokio::net::UdpSocket::bind((bind_ip, 0)).await {
                    Ok(s) => {
                        let _ = s.set_broadcast(true);
                        s
                    }
                    Err(e) => {
                        tracing::warn!("Не удалось открыть сокет LAN Discovery: {:?}", e);
                        return;
                    }
                };

                let computer_name =
                    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RemoteWard-Host".to_string());
                let local_ip = if bind_ip.is_unspecified() {
                    core_transport::get_local_ip()
                } else {
                    Some(bind_ip)
                }
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
                let broadcast_targets = get_broadcast_targets(&local_ip);

                // Отдельный сокет, привязанный к физическому LAN IP, чтобы broadcast-пакеты
                // не перехватывались маршрутами VPN-адаптеров (например, 255.255.255.255/32 через TUN)
                let lan_bcast_sock = local_ip
                    .parse::<std::net::Ipv4Addr>()
                    .ok()
                    .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
                    .and_then(|v4| {
                        let bind_addr = SocketAddr::new(std::net::IpAddr::V4(v4), 0);
                        std::net::UdpSocket::bind(bind_addr).ok().and_then(|s| {
                            let _ = s.set_broadcast(true);
                            let _ = s.set_nonblocking(true);
                            tokio::net::UdpSocket::from_std(s).ok()
                        })
                    });

                tracing::info!(
                    "LAN Discovery маяк активен: имя '{}', IP {}, порт {}",
                    computer_name,
                    local_ip,
                    core_protocol::DISCOVERY_PORT
                );

                while is_running_discovery.load(Ordering::Relaxed) {
                    let w = display_w_atomic.load(Ordering::Relaxed);
                    let h = display_h_atomic.load(Ordering::Relaxed);

                    let beacon = core_protocol::HostBeacon {
                        server_name: computer_name.clone(),
                        host_ip: local_ip.clone(),
                        control_port,
                        video_port,
                        display_width: if w > 0 { w } else { 2560 },
                        display_height: if h > 0 { h } else { 1440 },
                        max_fps: fps,
                        gpu_name: gpu_name_beacon.clone(),
                    };

                    if let Ok(bytes) = beacon.to_bytes() {
                        for target in &broadcast_targets {
                            let _ = broadcast_sock.send_to(&bytes, target).await;
                        }
                        if let Some(ref lan_sock) = lan_bcast_sock {
                            for target in &broadcast_targets {
                                if !target.ip().is_loopback() {
                                    let _ = lan_sock.send_to(&bytes, target).await;
                                }
                            }
                        }
                    }

                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
            })
        };

        (stun_tx_id, stun_task, discovery_task)
    }
}
pub(super) fn get_broadcast_targets(local_ip: &str) -> Vec<SocketAddr> {
    let mut targets = vec![
        SocketAddr::from(([255, 255, 255, 255], core_protocol::DISCOVERY_PORT)),
        SocketAddr::from(([127, 0, 0, 1], core_protocol::DISCOVERY_PORT)),
    ];
    if let Ok(ip) = local_ip.parse::<std::net::Ipv4Addr>() {
        let o = ip.octets();
        let subnet_bcast = std::net::Ipv4Addr::new(o[0], o[1], o[2], 255);
        targets.push(SocketAddr::from((
            subnet_bcast,
            core_protocol::DISCOVERY_PORT,
        )));
    }
    targets
}
