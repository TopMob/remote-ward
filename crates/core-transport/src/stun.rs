//! # STUN Client (RFC 5389) для определения публичного IP и обхода NAT (WAN)
//!
//! Позволяет хосту и клиенту узнать свой реальный публичный IP-адрес и внешний порт,
//! выделенный роутером/NAT (NAT Traversal), для прямого подключения через Интернет
//! из другого города без необходимости арендовать дорогостоящие VPS-серверы.
//!
//! Использует публичные STUN-серверы Google и Cloudflare по умолчанию.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

/// Магическая кука STUN (RFC 5389)
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// Тип сообщения: Binding Request
const BINDING_REQUEST: u16 = 0x0001;
/// Тип сообщения: Binding Success Response
const BINDING_RESPONSE: u16 = 0x0101;
/// Атрибут: XOR-MAPPED-ADDRESS (RFC 5389)
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// Атрибут: MAPPED-ADDRESS (устаревший RFC 3489)
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;

/// Список надежных публичных STUN-серверов
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];

#[derive(Debug, thiserror::Error)]
pub enum StunError {
    #[error("Ошибка ввода-вывода или DNS резолва STUN сервера: {0}")]
    Io(#[from] std::io::Error),
    #[error("STUN сервер не вернул сетевых адресов по DNS")]
    NoAddressesFound,
    #[error("Таймаут ожидания ответа STUN сервера")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error("STUN ответ слишком короткий ({0} байт)")]
    ResponseTooShort(usize),
    #[error("Неверный тип сообщения или Magic Cookie в ответе STUN")]
    InvalidResponse,
    #[error("Несовпадение Transaction ID в ответе STUN")]
    TransactionIdMismatch,
    #[error("В ответе STUN не найден атрибут Mapped Address")]
    NoMappedAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StunResult {
    /// Внешний публичный адрес
    pub public_addr: SocketAddr,
    /// Время отклика STUN-сервера
    pub rtt_ms: u32,
}

/// Формирует STUN Binding Request (20 байт) и возвращает пару `(запрос, transaction_id)`
pub fn build_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut request = [0u8; 20];
    request[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    request[2..4].copy_from_slice(&0u16.to_be_bytes()); // Message Length = 0
    request[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());

    // 12 псевдослучайных байт Transaction ID (время + PID + монотонный счётчик)
    static STUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = STUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut seed =
        nanos ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut tx_id = [0u8; 12];
    for chunk in tx_id.chunks_mut(4) {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bytes = ((seed >> 32) as u32).to_be_bytes();
        chunk.copy_from_slice(&bytes);
    }
    request[8..20].copy_from_slice(&tx_id);

    (request, tx_id)
}

/// Разбирает STUN Binding Success Response и проверяет Transaction ID
pub fn parse_binding_response(
    buf: &[u8],
    expected_tx_id: &[u8; 12],
) -> Result<SocketAddr, StunError> {
    if buf.len() < 20 {
        return Err(StunError::ResponseTooShort(buf.len()));
    }

    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let magic = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != BINDING_RESPONSE || magic != STUN_MAGIC_COOKIE {
        return Err(StunError::InvalidResponse);
    }

    if &buf[8..20] != expected_tx_id {
        return Err(StunError::TransactionIdMismatch);
    }

    let mut offset = 20;
    while offset + 4 <= buf.len() {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;

        if offset + attr_len > buf.len() {
            break;
        }

        if attr_type == ATTR_XOR_MAPPED_ADDRESS && attr_len >= 8 {
            let family = buf[offset + 1];
            if family == 0x01 {
                let xor_port = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]);
                let port = xor_port ^ (STUN_MAGIC_COOKIE >> 16) as u16;

                let xor_ip = u32::from_be_bytes([
                    buf[offset + 4],
                    buf[offset + 5],
                    buf[offset + 6],
                    buf[offset + 7],
                ]);
                let ip_u32 = xor_ip ^ STUN_MAGIC_COOKIE;
                let ip = IpAddr::V4(Ipv4Addr::from(ip_u32));

                return Ok(SocketAddr::new(ip, port));
            }
        } else if attr_type == ATTR_MAPPED_ADDRESS && attr_len >= 8 {
            let family = buf[offset + 1];
            if family == 0x01 {
                let port = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]);
                let ip = IpAddr::V4(Ipv4Addr::new(
                    buf[offset + 4],
                    buf[offset + 5],
                    buf[offset + 6],
                    buf[offset + 7],
                ));
                return Ok(SocketAddr::new(ip, port));
            }
        }

        // Выравнивание атрибутов STUN по границе 4 байт
        offset += (attr_len + 3) & !3;
    }

    Err(StunError::NoMappedAddress)
}

/// Выполняет STUN Binding Request через существующий UDP-сокет
pub async fn resolve_public_address(
    socket: &UdpSocket,
    stun_server: &str,
    timeout: Duration,
) -> Result<StunResult, StunError> {
    let local_is_ipv4 = socket.local_addr().map(|a| a.is_ipv4()).unwrap_or(true);
    let server_addr: SocketAddr = tokio::net::lookup_host(stun_server)
        .await?
        .find(|addr| addr.is_ipv4() == local_is_ipv4)
        .ok_or(StunError::NoAddressesFound)?;

    let (request, tx_id) = build_binding_request();

    let t0 = std::time::Instant::now();
    socket.send_to(&request, server_addr).await?;

    // Ожидаем ответ STUN Binding Response (игнорируя посторонние UDP-пакеты на сокете)
    let mut buf = [0u8; 512];
    let public_addr = tokio::time::timeout(timeout, async {
        loop {
            let (len, _src) = socket.recv_from(&mut buf).await?;
            if let Ok(addr) = parse_binding_response(&buf[..len], &tx_id) {
                return Ok::<SocketAddr, StunError>(addr);
            }
        }
    })
    .await??;

    let rtt_ms = t0.elapsed().as_millis() as u32;
    Ok(StunResult {
        public_addr,
        rtt_ms,
    })
}

/// Пытается определить внешний адрес, опрашивая список серверов по очереди
pub async fn discover_public_endpoint(socket: &UdpSocket) -> Option<StunResult> {
    for &server in DEFAULT_STUN_SERVERS {
        if let Ok(res) = resolve_public_address(socket, server, Duration::from_millis(1500)).await {
            tracing::info!(
                "[WAN NAT] Внешний публичный адрес определен через {}: {} (RTT: {} мс)",
                server,
                res.public_addr,
                res.rtt_ms
            );
            return Some(res);
        }
    }
    tracing::info!(
        "[WAN NAT] Публичный STUN-адрес не определен (активен режим локальной сети LAN)"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stun_header_building() {
        let (request, tx_id) = build_binding_request();

        assert_eq!(u16::from_be_bytes([request[0], request[1]]), 0x0001);
        assert_eq!(
            u32::from_be_bytes([request[4], request[5], request[6], request[7]]),
            0x2112_A442
        );
        assert_eq!(&request[8..20], &tx_id);
    }

    #[test]
    fn test_stun_parse_xor_mapped_response() {
        let (_, tx_id) = build_binding_request();
        let expected_ip = Ipv4Addr::new(203, 0, 113, 42);
        let expected_port: u16 = 48001;

        let xor_port = expected_port ^ (STUN_MAGIC_COOKIE >> 16) as u16;
        let xor_ip = u32::from(expected_ip) ^ STUN_MAGIC_COOKIE;

        let mut resp = [0u8; 32];
        resp[0..2].copy_from_slice(&BINDING_RESPONSE.to_be_bytes());
        resp[2..4].copy_from_slice(&12u16.to_be_bytes());
        resp[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp[8..20].copy_from_slice(&tx_id);

        // ATTR_XOR_MAPPED_ADDRESS (type=0x0020, len=8)
        resp[20..22].copy_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp[22..24].copy_from_slice(&8u16.to_be_bytes());
        resp[24] = 0;
        resp[25] = 0x01; // IPv4
        resp[26..28].copy_from_slice(&xor_port.to_be_bytes());
        resp[28..32].copy_from_slice(&xor_ip.to_be_bytes());

        let parsed = parse_binding_response(&resp, &tx_id).expect("valid XOR-MAPPED-ADDRESS");
        assert_eq!(
            parsed,
            SocketAddr::new(IpAddr::V4(expected_ip), expected_port)
        );

        let wrong_tx = [0xAA; 12];
        assert!(matches!(
            parse_binding_response(&resp, &wrong_tx),
            Err(StunError::TransactionIdMismatch)
        ));
        assert!(matches!(
            parse_binding_response(&[0x52, 0x57, 0, 1], &tx_id),
            Err(StunError::ResponseTooShort(_))
        ));
    }
}
