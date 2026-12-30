//! # STUN Client (RFC 5389) для определения публичного IP и обхода NAT (WAN)
//!
//! Позволяет хосту и клиенту узнать свой реальный публичный IP-адрес и внешний порт,
//! выделенный роутером/NAT (NAT Traversal), для прямого подключения через Интернет
//! из другого города без необходимости арендовать дорогостоящие VPS-серверы.
//!
//! Использует публичные STUN-серверы Google и Cloudflare по умолчанию.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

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
    #[error("STUN ответ слишком короткий ({0} байт)")]
    ResponseTooShort(usize),
    #[error("Неверный тип сообщения или Magic Cookie в ответе STUN")]
    InvalidResponse,
    #[error("Несовпадение Transaction ID в ответе STUN")]
    TransactionIdMismatch,
    #[error("В ответе STUN не найден атрибут Mapped Address")]
    NoMappedAddress,
}

#[cfg(windows)]
mod os_rng {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut core::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }

    pub fn fill_random(buf: &mut [u8]) -> Result<(), i32> {
        // SAFETY: `buf.as_mut_ptr()` указывает на валидный изменяемый буфер длиной `buf.len()`;
        // при флаге `BCRYPT_USE_SYSTEM_PREFERRED_RNG` дескриптор алгоритма передается как `NULL`.
        let status = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status >= 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
}

fn fill_fallback_tx_id(tx_id: &mut [u8; 12]) {
    static STUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = STUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let stack_addr = (tx_id as *const [u8; 12] as usize) as u64;
    let mut state = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ stack_addr.rotate_left(17)
        ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for chunk in tx_id.chunks_mut(4) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        chunk.copy_from_slice(&((z >> 32) as u32).to_be_bytes());
    }
}

fn generate_transaction_id() -> [u8; 12] {
    let mut tx_id = [0u8; 12];
    #[cfg(windows)]
    if let Err(status) = os_rng::fill_random(&mut tx_id) {
        tracing::warn!(
            "BCryptGenRandom завершился с ошибкой NTSTATUS={:#x}, используем резервный генератор STUN TX ID",
            status
        );
        fill_fallback_tx_id(&mut tx_id);
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        let ok = std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut tx_id))
            .is_ok();
        if !ok {
            fill_fallback_tx_id(&mut tx_id);
        }
    }
    tx_id
}

/// Формирует STUN Binding Request (20 байт) и возвращает пару `(запрос, transaction_id)`
pub fn build_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut request = [0u8; 20];
    request[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    request[2..4].copy_from_slice(&0u16.to_be_bytes()); // Message Length = 0
    request[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());

    let tx_id = generate_transaction_id();
    request[8..20].copy_from_slice(&tx_id);

    (request, tx_id)
}

fn is_usable_mapped_addr(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip().to_canonical() {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_loopback()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && !v4.is_link_local()
        }
        IpAddr::V6(v6) => {
            let is_link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            !v6.is_unspecified() && !v6.is_loopback() && !v6.is_multicast() && !is_link_local
        }
    }
}

fn decode_mapped_address(
    attr_type: u16,
    attr: &[u8],
    tx_id: &[u8; 12],
) -> Result<Option<SocketAddr>, StunError> {
    if attr.len() < 2 {
        return Err(StunError::InvalidResponse);
    }
    let family = attr[1];
    let is_xor = attr_type == ATTR_XOR_MAPPED_ADDRESS;
    let addr = match family {
        0x01 => {
            if attr.len() != 8 {
                return Err(StunError::InvalidResponse);
            }
            let raw_port = u16::from_be_bytes([attr[2], attr[3]]);
            let raw_ip = u32::from_be_bytes([attr[4], attr[5], attr[6], attr[7]]);
            let port = if is_xor {
                raw_port ^ (STUN_MAGIC_COOKIE >> 16) as u16
            } else {
                raw_port
            };
            let ip = if is_xor {
                raw_ip ^ STUN_MAGIC_COOKIE
            } else {
                raw_ip
            };
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
        }
        0x02 => {
            if attr.len() != 20 {
                return Err(StunError::InvalidResponse);
            }
            let raw_port = u16::from_be_bytes([attr[2], attr[3]]);
            let port = if is_xor {
                raw_port ^ (STUN_MAGIC_COOKIE >> 16) as u16
            } else {
                raw_port
            };
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&attr[4..20]);
            if is_xor {
                let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
                for i in 0..4 {
                    octets[i] ^= cookie[i];
                }
                for i in 0..12 {
                    octets[4 + i] ^= tx_id[i];
                }
            }
            SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port)
        }
        _ => return Ok(None),
    };
    Ok(is_usable_mapped_addr(addr).then_some(addr))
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
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let magic = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != BINDING_RESPONSE || magic != STUN_MAGIC_COOKIE {
        return Err(StunError::InvalidResponse);
    }

    if &buf[8..20] != expected_tx_id {
        return Err(StunError::TransactionIdMismatch);
    }

    // RFC 5389: Message Length обязан быть кратен 4 байтам и не выходить за пределы буфера
    let Some(msg_end) = 20usize.checked_add(msg_len) else {
        return Err(StunError::InvalidResponse);
    };
    if !msg_len.is_multiple_of(4) || msg_end > buf.len() {
        return Err(StunError::InvalidResponse);
    }

    let mut xor_mapped: Option<SocketAddr> = None;
    let mut mapped: Option<SocketAddr> = None;

    let mut offset = 20;
    while offset + 4 <= msg_end {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;

        if attr_len > msg_end - offset {
            return Err(StunError::InvalidResponse);
        }

        if attr_type == ATTR_XOR_MAPPED_ADDRESS {
            if let Some(addr) =
                decode_mapped_address(attr_type, &buf[offset..offset + attr_len], expected_tx_id)?
            {
                if xor_mapped.is_none() {
                    xor_mapped = Some(addr);
                }
            }
        } else if attr_type == ATTR_MAPPED_ADDRESS {
            if let Some(addr) =
                decode_mapped_address(attr_type, &buf[offset..offset + attr_len], expected_tx_id)?
            {
                if mapped.is_none() {
                    mapped = Some(addr);
                }
            }
        }

        // Выравнивание атрибутов STUN по границе 4 байт
        let padded_len = (attr_len + 3) & !3;
        if padded_len > msg_end - offset {
            return Err(StunError::InvalidResponse);
        }
        offset += padded_len;
    }

    xor_mapped.or(mapped).ok_or(StunError::NoMappedAddress)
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

    fn make_stun_header(tx_id: &[u8; 12], msg_len: u16) -> [u8; 20] {
        let mut hdr = [0u8; 20];
        hdr[0..2].copy_from_slice(&BINDING_RESPONSE.to_be_bytes());
        hdr[2..4].copy_from_slice(&msg_len.to_be_bytes());
        hdr[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        hdr[8..20].copy_from_slice(tx_id);
        hdr
    }

    fn push_mapped_attr(buf: &mut Vec<u8>, ip: Ipv4Addr, port: u16) {
        buf.extend_from_slice(&ATTR_MAPPED_ADDRESS.to_be_bytes());
        buf.extend_from_slice(&8u16.to_be_bytes());
        buf.push(0);
        buf.push(0x01);
        buf.extend_from_slice(&port.to_be_bytes());
        buf.extend_from_slice(&ip.octets());
    }

    fn push_xor_mapped_attr(buf: &mut Vec<u8>, ip: Ipv4Addr, port: u16) {
        let xor_port = port ^ (STUN_MAGIC_COOKIE >> 16) as u16;
        let xor_ip = u32::from(ip) ^ STUN_MAGIC_COOKIE;
        buf.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        buf.extend_from_slice(&8u16.to_be_bytes());
        buf.push(0);
        buf.push(0x01);
        buf.extend_from_slice(&xor_port.to_be_bytes());
        buf.extend_from_slice(&xor_ip.to_be_bytes());
    }

    #[test]
    fn test_stun_validates_msg_len_bounds_and_alignment() {
        let (_, tx_id) = build_binding_request();

        // 1. Non-4-byte-aligned msg_len must be rejected
        let mut unaligned = Vec::from(make_stun_header(&tx_id, 10));
        unaligned.extend_from_slice(&[0u8; 12]);
        assert!(matches!(
            parse_binding_response(&unaligned, &tx_id),
            Err(StunError::InvalidResponse)
        ));

        // 2. msg_len exceeding buf.len() must be rejected
        let mut truncated = Vec::from(make_stun_header(&tx_id, 24));
        push_xor_mapped_attr(&mut truncated, Ipv4Addr::new(198, 51, 100, 1), 1234);
        assert!(matches!(
            parse_binding_response(&truncated, &tx_id),
            Err(StunError::InvalidResponse)
        ));

        // 3. Attribute trailing beyond 20 + msg_len must NOT be parsed
        let mut trailing = Vec::from(make_stun_header(&tx_id, 0));
        push_xor_mapped_attr(&mut trailing, Ipv4Addr::new(198, 51, 100, 2), 4567);
        assert!(matches!(
            parse_binding_response(&trailing, &tx_id),
            Err(StunError::NoMappedAddress)
        ));
    }

    #[test]
    fn test_stun_prefers_xor_mapped_over_mapped_address() {
        let (_, tx_id) = build_binding_request();
        let mapped_ip = Ipv4Addr::new(10, 0, 0, 99);
        let mapped_port = 1111;
        let xor_ip = Ipv4Addr::new(203, 0, 113, 77);
        let xor_port = 55555;

        // Place MAPPED_ADDRESS BEFORE XOR_MAPPED_ADDRESS; parser must scan all attributes and prefer XOR
        let mut both = Vec::from(make_stun_header(&tx_id, 24));
        push_mapped_attr(&mut both, mapped_ip, mapped_port);
        push_xor_mapped_attr(&mut both, xor_ip, xor_port);
        assert_eq!(
            parse_binding_response(&both, &tx_id).unwrap(),
            SocketAddr::new(IpAddr::V4(xor_ip), xor_port)
        );

        // Fallback to MAPPED_ADDRESS when XOR_MAPPED_ADDRESS is absent
        let mut mapped_only = Vec::from(make_stun_header(&tx_id, 12));
        push_mapped_attr(&mut mapped_only, mapped_ip, mapped_port);
        assert_eq!(
            parse_binding_response(&mapped_only, &tx_id).unwrap(),
            SocketAddr::new(IpAddr::V4(mapped_ip), mapped_port)
        );
    }

    #[test]
    fn test_stun_csprng_transaction_ids_are_unique() {
        let (_, tx1) = build_binding_request();
        let (_, tx2) = build_binding_request();
        assert_ne!(tx1, [0u8; 12]);
        assert_ne!(tx1, tx2);

        #[cfg(windows)]
        {
            let mut rng_buf = [0u8; 12];
            os_rng::fill_random(&mut rng_buf).expect("BCryptGenRandom must succeed on Windows");
        }
    }

    fn push_ipv6_mapped_attr(buf: &mut Vec<u8>, ip: Ipv6Addr, port: u16) {
        buf.extend_from_slice(&ATTR_MAPPED_ADDRESS.to_be_bytes());
        buf.extend_from_slice(&20u16.to_be_bytes());
        buf.push(0);
        buf.push(0x02);
        buf.extend_from_slice(&port.to_be_bytes());
        buf.extend_from_slice(&ip.octets());
    }

    fn push_ipv6_xor_mapped_attr(buf: &mut Vec<u8>, ip: Ipv6Addr, port: u16, tx_id: &[u8; 12]) {
        let xor_port = port ^ (STUN_MAGIC_COOKIE >> 16) as u16;
        let mut octets = ip.octets();
        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
        for i in 0..4 {
            octets[i] ^= cookie[i];
        }
        for i in 0..12 {
            octets[4 + i] ^= tx_id[i];
        }
        buf.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        buf.extend_from_slice(&20u16.to_be_bytes());
        buf.push(0);
        buf.push(0x02);
        buf.extend_from_slice(&xor_port.to_be_bytes());
        buf.extend_from_slice(&octets);
    }

    #[test]
    fn test_stun_parses_ipv6_mapped_and_prefers_xor() {
        let (_, tx_id) = build_binding_request();
        let mapped_ip: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let xor_ip: Ipv6Addr = "2001:db8:abcd::42".parse().unwrap();

        let mut both = Vec::from(make_stun_header(&tx_id, 48));
        push_ipv6_mapped_attr(&mut both, mapped_ip, 30000);
        push_ipv6_xor_mapped_attr(&mut both, xor_ip, 48001, &tx_id);
        assert_eq!(
            parse_binding_response(&both, &tx_id).unwrap(),
            SocketAddr::new(IpAddr::V6(xor_ip), 48001)
        );

        let mut mapped_only = Vec::from(make_stun_header(&tx_id, 24));
        push_ipv6_mapped_attr(&mut mapped_only, mapped_ip, 3478);
        assert_eq!(
            parse_binding_response(&mapped_only, &tx_id).unwrap(),
            SocketAddr::new(IpAddr::V6(mapped_ip), 3478)
        );
    }

    #[test]
    fn test_stun_rejects_error_response_and_bad_attr_lengths() {
        let (_, tx_id) = build_binding_request();

        let mut err_resp = make_stun_header(&tx_id, 0);
        err_resp[0..2].copy_from_slice(&0x0111u16.to_be_bytes());
        assert!(matches!(
            parse_binding_response(&err_resp, &tx_id),
            Err(StunError::InvalidResponse)
        ));

        // IPv4 address attribute must be exactly 8 bytes
        let mut v4_too_long = Vec::from(make_stun_header(&tx_id, 16));
        v4_too_long.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        v4_too_long.extend_from_slice(&12u16.to_be_bytes());
        v4_too_long.extend_from_slice(&[0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            parse_binding_response(&v4_too_long, &tx_id),
            Err(StunError::InvalidResponse)
        ));

        // IPv6 address attribute must be exactly 20 bytes
        let mut v6_too_short = Vec::from(make_stun_header(&tx_id, 12));
        v6_too_short.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        v6_too_short.extend_from_slice(&8u16.to_be_bytes());
        v6_too_short.extend_from_slice(&[0, 0x02, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            parse_binding_response(&v6_too_short, &tx_id),
            Err(StunError::InvalidResponse)
        ));

        // Truncated 1-byte address attribute must not panic
        let mut tiny_attr = Vec::from(make_stun_header(&tx_id, 8));
        tiny_attr.extend_from_slice(&ATTR_MAPPED_ADDRESS.to_be_bytes());
        tiny_attr.extend_from_slice(&1u16.to_be_bytes());
        tiny_attr.extend_from_slice(&[0, 0, 0, 0]);
        assert!(matches!(
            parse_binding_response(&tiny_attr, &tx_id),
            Err(StunError::InvalidResponse)
        ));
    }

    #[test]
    fn test_stun_rejects_unusable_mapped_addresses_and_falls_back() {
        let (_, tx_id) = build_binding_request();
        let bad_v4 = [
            (Ipv4Addr::new(203, 0, 113, 1), 0),
            (Ipv4Addr::UNSPECIFIED, 48001),
            (Ipv4Addr::LOCALHOST, 48001),
            (Ipv4Addr::new(224, 0, 0, 1), 48001),
            (Ipv4Addr::BROADCAST, 48001),
            (Ipv4Addr::new(169, 254, 1, 1), 48001),
        ];
        for (ip, port) in bad_v4 {
            let mut pkt = Vec::from(make_stun_header(&tx_id, 12));
            push_xor_mapped_attr(&mut pkt, ip, port);
            assert!(
                matches!(
                    parse_binding_response(&pkt, &tx_id),
                    Err(StunError::NoMappedAddress)
                ),
                "expected rejection for {ip}:{port}"
            );
        }

        let bad_v6: [Ipv6Addr; 5] = [
            Ipv6Addr::UNSPECIFIED,
            Ipv6Addr::LOCALHOST,
            "ff02::1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "::ffff:127.0.0.1".parse().unwrap(),
        ];
        for ip in bad_v6 {
            let mut pkt = Vec::from(make_stun_header(&tx_id, 24));
            push_ipv6_xor_mapped_attr(&mut pkt, ip, 48001, &tx_id);
            assert!(
                matches!(
                    parse_binding_response(&pkt, &tx_id),
                    Err(StunError::NoMappedAddress)
                ),
                "expected rejection for {ip}:48001"
            );
        }

        // Invalid XOR-MAPPED-ADDRESS falls back to valid MAPPED-ADDRESS
        let mut fallback = Vec::from(make_stun_header(&tx_id, 24));
        push_xor_mapped_attr(&mut fallback, Ipv4Addr::UNSPECIFIED, 0);
        push_mapped_attr(&mut fallback, Ipv4Addr::new(203, 0, 113, 9), 48009);
        assert_eq!(
            parse_binding_response(&fallback, &tx_id).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 48009)
        );
    }
}
