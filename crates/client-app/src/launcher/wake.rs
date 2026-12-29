use super::AppConfig;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::UdpSocket, sync::oneshot, task::JoinHandle};
use windows::Win32::{
    NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
    Networking::WinSock::{IpDadStatePreferred, AF_INET},
};

const LIMIT: Duration = Duration::from_secs(60);
const COOLDOWN: Duration = Duration::from_secs(15);
const LOCAL: &str = "Для пробуждения нужен IPv4 в локальной сети Ethernet или Wi-Fi";
const TIMEOUT: &str = "Хост не ответил. Проверьте питание, адрес, токен и запуск Remote-Ward.";
const MATCHED: &str = "Хост ответил. Версии протокола совместимы.";
const MISMATCH: &str = "Хост ответил с другой версией протокола. Обновите оба ПК.";

fn parse_mac(input: &str) -> Option<[u8; 6]> {
    let mut bytes = [0u8; 6];
    let input = input.trim();
    let sep = *input.as_bytes().get(2)?;
    if input.len() != 17 || !matches!(sep, b':' | b'-') {
        return None;
    }
    let mut fields = input.split(sep as char);
    for b in &mut bytes {
        let field = fields.next()?;
        if field.len() != 2 || !field.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *b = u8::from_str_radix(field, 16).ok()?;
    }
    valid_mac(bytes).then_some(bytes)
}

fn valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}

fn magic(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for copy in packet[6..].chunks_exact_mut(6) {
        copy.copy_from_slice(&mac);
    }
    packet
}

fn broadcast(local: Ipv4Addr, bits: u8, target: Ipv4Addr) -> Option<Ipv4Addr> {
    if !local.is_private() || !target.is_private() || local == target || !(8..=30).contains(&bits) {
        return None;
    }
    let mask = u32::MAX << (32 - bits);
    let net = u32::from(local) & mask;
    let end = net | !mask;
    let ip = u32::from(target);
    (ip > net && ip < end && Ipv4Addr::from(net).is_private() && Ipv4Addr::from(end).is_private())
        .then(|| Ipv4Addr::from(end))
}

fn route(target: Ipv4Addr) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let mut index = 0;
    let mut table = std::ptr::null_mut();
    // SAFETY: all output pointers are writable. The OS provides NumEntries
    // contiguous IPv4 rows, copied before FreeMibTable releases the buffer.
    unsafe {
        if GetBestInterface(u32::from_ne_bytes(target.octets()), &mut index) != 0 {
            return None;
        }
        let mut iface = MIB_IF_ROW2 {
            InterfaceIndex: index,
            ..Default::default()
        };
        if GetIfEntry2(&mut iface).is_err()
            || iface.OperStatus != IfOperStatusUp
            || !matches!(iface.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
        {
            return None;
        }
        GetUnicastIpAddressTable(AF_INET, &mut table).ok().ok()?;
        if table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
            (*table).NumEntries as usize,
        );
        let result = rows
            .iter()
            .filter(|row| {
                row.InterfaceIndex == index
                    && row.DadState == IpDadStatePreferred
                    && !row.SkipAsSource.as_bool()
            })
            .filter_map(|row| {
                let local = Ipv4Addr::from(row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
                let bcast = broadcast(local, row.OnLinkPrefixLength, target)?;
                Some((row.OnLinkPrefixLength, local, bcast))
            })
            .max_by_key(|r| r.0)
            .map(|(_, local, end)| (local, end));
        FreeMibTable(table.cast());
        result
    }
}

async fn wake(target: SocketAddr, mac: [u8; 6]) -> Result<Ipv4Addr, &'static str> {
    let SocketAddr::V4(addr) = target else {
        return Err(LOCAL);
    };
    if !addr.ip().is_private() || !valid_mac(mac) {
        return Err(LOCAL);
    }
    let (source, dest) = tokio::task::spawn_blocking(move || route(*addr.ip()))
        .await
        .ok()
        .flatten()
        .ok_or(LOCAL)?;
    let error = "Не удалось отправить пакет Wake-on-LAN";
    let sock = UdpSocket::bind((source, 0)).await.map_err(|_| error)?;
    sock.set_broadcast(true).map_err(|_| error)?;
    for i in 0..3 {
        if i != 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        sock.send_to(&magic(mac), (dest, 9))
            .await
            .map_err(|_| error)?;
    }
    Ok(source)
}

async fn wait_for_host(
    sock: Arc<UdpSocket>,
    peer: SocketAddr,
    token: u64,
    retry: bool,
    limit: Duration,
) -> &'static str {
    let check = async {
        loop {
            match core_transport::secure::Control::connect(sock.clone(), peer, token).await {
                Ok(_) => return MATCHED,
                Err(e) if e.kind() == std::io::ErrorKind::Unsupported => return MISMATCH,
                Err(_) if !retry => return TIMEOUT,
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    };
    tokio::time::timeout(limit, check).await.unwrap_or(TIMEOUT)
}

async fn check(
    endpoint: String,
    token: u64,
    mac: Option<[u8; 6]>,
) -> Result<&'static str, &'static str> {
    let (peer, bind) = if let Some(mac) = mac {
        let target = endpoint.parse().map_err(|_| LOCAL)?;
        let local = wake(target, mac).await?;
        (target, SocketAddr::from((local, 0)))
    } else {
        let peer = tokio::time::timeout(Duration::from_secs(4), tokio::net::lookup_host(&endpoint))
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|addresses| addresses.min_by_key(SocketAddr::is_ipv6))
            .ok_or("Не удалось определить адрес хоста")?;
        let bind = if peer.is_ipv4() {
            SocketAddr::from(([0; 4], 0))
        } else {
            SocketAddr::from(([0; 8], 0))
        };
        (peer, bind)
    };
    let sock = UdpSocket::bind(bind)
        .await
        .map_err(|_| "Не удалось открыть UDP-сокет")?;
    core_transport::optimize_udp_socket(&sock);
    Ok(wait_for_host(Arc::new(sock), peer, token, mac.is_some(), LIMIT).await)
}

#[derive(Default)]
pub(crate) struct HostCheck {
    target: String,
    draft: String,
    note: Option<&'static str>,
    last_wake: Option<Instant>,
    pending: Option<(JoinHandle<()>, oneshot::Receiver<&'static str>)>,
}

impl Drop for HostCheck {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl HostCheck {
    pub(crate) fn cancel(&mut self) {
        self.note = None;
        if let Some((task, _)) = self.pending.take() {
            task.abort();
            self.note = Some("Ожидание отменено");
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    fn start(&mut self, token: &str, mac: Option<[u8; 6]>) {
        let Some(token) = host_server::HostConfig::parse_auth_token_str(token) else {
            self.note = Some("Для проверки ответа введите токен хоста");
            return;
        };
        let endpoint = self.target.clone();
        if mac.is_some() {
            if self.cooldown() > 0 {
                return;
            }
            self.last_wake = Some(Instant::now());
            self.note = Some("Пробуждение и ожидание ответа хоста до 60 секунд…");
        } else {
            self.note = Some("Проверка протокола хоста…");
        }
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = check(endpoint, token, mac).await.unwrap_or_else(|e| e);
            let _ = tx.send(result);
        });
        self.pending = Some((task, rx));
    }

    fn cooldown(&self) -> u64 {
        self.last_wake.map_or(0, |t| {
            COOLDOWN.as_secs().saturating_sub(t.elapsed().as_secs())
        })
    }

    fn select(&mut self, endpoint: &str, saved: Option<[u8; 6]>) {
        if self.target != endpoint {
            self.cancel();
            self.note = None;
            self.target = endpoint.to_owned();
            self.draft = saved
                .map(|mac| mac.map(|b| format!("{b:02X}")).join(":"))
                .unwrap_or_default();
        }
    }

    pub(super) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
        endpoint: &str,
        token: &str,
        idle: bool,
    ) {
        let saved = config.wake_macs.get(endpoint).copied();
        self.select(endpoint, saved);
        if endpoint.is_empty() {
            return;
        }
        if let Some((_, rx)) = &mut self.pending {
            match rx.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                }
                result => {
                    self.note = Some(result.unwrap_or("Проверка прервана"));
                    self.pending = None;
                }
            }
        }
        if self.busy() {
            if ui.button("Отменить ожидание").clicked() {
                self.cancel();
            }
        } else {
            let can_wake = endpoint
                .parse::<SocketAddr>()
                .is_ok_and(|a| matches!(a,SocketAddr::V4(v) if v.ip().is_private()));
            if can_wake {
                ui.push_id(endpoint, |ui| {
                    ui.collapsing("Wake-on-LAN · MAC-адрес", |ui| {
                        ui.label(format!("Сетевая карта {endpoint} в этой локальной сети"));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft)
                                .hint_text("00:11:22:33:44:55")
                                .char_limit(32)
                                .desired_width(165.),
                        );
                        let parsed = parse_mac(&self.draft);
                        if !self.draft.is_empty() && parsed.is_none() {
                            ui.label(
                                "Нужны шесть пар цифр 0–9 или букв A–F и индивидуальный адрес.",
                            );
                        }
                        if ui
                            .add_enabled(
                                parsed != saved && (parsed.is_some() || self.draft.is_empty()),
                                egui::Button::new(if self.draft.is_empty() {
                                    "Удалить MAC"
                                } else {
                                    "Сохранить MAC"
                                }),
                            )
                            .clicked()
                        {
                            self.note = if config.set_wake_mac(endpoint, parsed).is_ok() {
                                Some("Профиль обновлён")
                            } else {
                                Some("Не удалось сохранить MAC")
                            };
                        }
                    });
                });
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(idle, egui::Button::new("Проверить совместимость"))
                    .clicked()
                {
                    self.start(token, None);
                }
                if can_wake && saved.is_some() {
                    let remaining = self.cooldown();
                    let label = if remaining == 0 {
                        "Разбудить".to_owned()
                    } else {
                        format!("Повтор через {remaining} с")
                    };
                    if ui
                        .add_enabled(
                            idle && remaining == 0 && parse_mac(&self.draft) == saved,
                            egui::Button::new(label),
                        )
                        .clicked()
                    {
                        self.start(token, saved);
                    }
                }
            });
        }
        if let Some(text) = self.note {
            if text == MATCHED {
                ui.label(format!(
                    "{text} Версия v{}.",
                    core_protocol::PROTOCOL_VERSION
                ));
            } else {
                ui.label(text);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_is_exact_and_invalid_addresses_are_rejected() {
        let mac = parse_mac("02:aB:CD:12:34:56").unwrap();
        assert_eq!(parse_mac("02-AB-CD-12-34-56"), Some(mac));
        for bad in [
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:02:03:04:05:06",
            "02:11-22:33:44:55",
            "02:11:22:33:44:5z",
            "02:11:22:33:44:55:66",
        ] {
            assert!(parse_mac(bad).is_none());
        }
        let packet = magic(mac);
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[255; 6]);
        assert_eq!(packet[6..], mac.repeat(16));
    }

    #[test]
    fn only_on_link_private_peers_have_a_broadcast() {
        let local = Ipv4Addr::new(192, 168, 4, 70);
        let remote = Ipv4Addr::new(192, 168, 4, 75);
        assert_eq!(
            broadcast(local, 26, remote),
            Some(Ipv4Addr::new(192, 168, 4, 127))
        );
        for addr in [
            local,
            Ipv4Addr::new(192, 168, 4, 64),
            Ipv4Addr::new(192, 168, 4, 127),
            Ipv4Addr::new(192, 168, 4, 130),
            Ipv4Addr::new(8, 8, 8, 8),
        ] {
            assert_eq!(broadcast(local, 26, addr), None);
        }
        for bits in [0, 8, 31, 32, 255] {
            assert!(broadcast(local, bits, remote).is_none());
        }
    }

    #[tokio::test]
    async fn only_authenticated_reply_confirms_compatibility() {
        let host = core_transport::secure::Control::server(Arc::new(
            UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        ));
        let addr = host.raw.local_addr().unwrap();
        let client = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server = async {
            let mut buf = [0; 512];
            let (n, from) = host.raw.recv_from(&mut buf).await.unwrap();
            assert!(host
                .incoming(from, 42, &buf[..n], &mut [0; 512])
                .await
                .is_none());
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                wait_for_host(client.clone(), addr, 42, true, Duration::from_secs(2)),
                server
            )
        })
        .await
        .unwrap();
        assert_eq!(reply, MATCHED);
        assert_eq!(
            wait_for_host(client, addr, 42, true, Duration::from_millis(40)).await,
            TIMEOUT
        );
    }

    #[tokio::test]
    async fn changing_profile_cancels_wait_without_resetting_cooldown() {
        let mut config = AppConfig::default();
        let target = "192.168.1.12:48001";
        config.wake_macs.insert(target.into(), [2; 6]);
        let restored: AppConfig =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        let mut state = HostCheck::default();
        state.select(target, restored.wake_macs.get(target).copied());
        assert_eq!(state.draft, "02:02:02:02:02:02");
        let (tx, rx) = oneshot::channel();
        state.pending = Some((tokio::spawn(std::future::pending()), rx));
        state.last_wake = Some(Instant::now());
        let other = "192.168.1.12:49000";
        state.select(other, restored.wake_macs.get(other).copied());
        assert!(tx.is_closed() && !state.busy() && state.draft.is_empty());
        state.start("42", Some([2; 6]));
        assert!(!state.busy() && state.cooldown() > 0);
    }
}
