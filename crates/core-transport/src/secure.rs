//! One Noise association per connection. Even nonces identify control/input,
//! odd nonces identify media. Each lane has its own replay window.
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::net::UdpSocket;

const HELLO: &[u8; 4] = b"RWN2";
const MAX: usize = 8192;
fn handshake(token: u64, client: bool) -> io::Result<snow::HandshakeState> {
    if token == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let key: [u8; 32] = Sha256::digest(token.to_be_bytes()).into();
    let b = snow::Builder::new(
        "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s"
            .parse()
            .map_err(io::Error::other)?,
    )
    .prologue(b"remote-ward/v2")
    .map_err(io::Error::other)?
    .psk(0, &key)
    .map_err(io::Error::other)?;
    if client {
        b.build_initiator()
    } else {
        b.build_responder()
    }
    .map_err(io::Error::other)
}

#[derive(Default)]
struct Window {
    top: u64,
    bits: u128,
}
impl Window {
    fn accept(&mut self, n: u64) -> bool {
        if n > self.top {
            self.bits = self
                .bits
                .checked_shl((n - self.top).min(128) as u32)
                .unwrap_or(0);
            self.top = n;
        }
        let delta = self.top - n;
        if delta >= 128 || self.bits & (1 << delta) != 0 {
            return false;
        }
        self.bits |= 1 << delta;
        true
    }
}
struct Peer {
    egress: Mutex<crate::egress::Egress>,
    addr: SocketAddr,
    state: snow::StatelessTransportState,
    media_session: AtomicU64,
    tx: [AtomicU64; 2],
    rx: [Mutex<Window>; 2],
}
impl Peer {
    fn new(addr: SocketAddr, h: snow::HandshakeState) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            egress: Default::default(),
            addr,
            state: h
                .into_stateless_transport_mode()
                .map_err(io::Error::other)?,
            media_session: AtomicU64::new(0),
            tx: Default::default(),
            rx: Default::default(),
        }))
    }
    #[allow(deprecated)] // fetch_update supports the workspace MSRV
    fn seal<'a>(&self, lane: usize, data: &[u8], buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
        let seq = self.tx[lane]
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < u64::MAX / 2).then_some(n + 1)
            })
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let nonce = seq * 2 + lane as u64;
        buf[..8].copy_from_slice(&nonce.to_be_bytes());
        let n = self
            .state
            .write_message(nonce, data, &mut buf[8..])
            .map_err(io::Error::other)?;
        Ok(&buf[..8 + n])
    }
    fn open(&self, lane: usize, data: &[u8], buf: &mut [u8]) -> Option<(usize, u64)> {
        if data.len() <= 24 || data.len() - 24 > buf.len() {
            return None;
        }
        let nonce = u64::from_be_bytes(data[..8].try_into().ok()?);
        if nonce % 2 != lane as u64 {
            return None;
        }
        let n = self.state.read_message(nonce, &data[8..], buf).ok()?;
        let sequence = nonce / 2;
        self.rx[lane]
            .lock()
            .accept(sequence)
            .then_some((n, sequence))
    }
}
type Active = Arc<RwLock<Option<Arc<Peer>>>>;
pub struct Control {
    pub raw: Arc<UdpSocket>,
    active: Active,
    pending: Mutex<Option<Arc<Peer>>>,
    confirmed: Mutex<Option<Arc<Peer>>>,
}
impl Control {
    pub fn outbound_bytes(&self) -> u64 {
        self.active
            .read()
            .as_ref()
            .map_or(0, |p| p.egress.lock().total)
    }
    pub fn set_outbound_rate(&self, kbps: u32) -> crate::Traffic {
        self.active
            .read()
            .as_ref()
            .map(|p| p.egress.lock().configure(kbps))
            .unwrap_or_default()
    }

    pub fn outbound_delay(&self) -> Duration {
        outbound_delay(&self.active)
    }

    pub fn server(raw: Arc<UdpSocket>) -> Self {
        Self {
            raw,
            active: Default::default(),
            pending: Default::default(),
            confirmed: Default::default(),
        }
    }
    pub async fn connect(raw: Arc<UdpSocket>, host: SocketAddr, token: u64) -> io::Result<Self> {
        let mut buf = [0; 256];
        for _ in 0..4 {
            let mut h = handshake(token, true)?;
            buf[..4].copy_from_slice(HELLO);
            let n = h
                .write_message(&[], &mut buf[4..])
                .map_err(io::Error::other)?;
            raw.send_to(&buf[..n + 4], host).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(750);
            while let Ok(Ok((n, src))) =
                tokio::time::timeout_at(deadline, raw.recv_from(&mut buf)).await
            {
                if src == host && (52..=53).contains(&n) && buf.starts_with(HELLO) {
                    let mut version = [0; 64];
                    let Ok(len) = h.read_message(&buf[4..n], &mut version) else {
                        continue;
                    };
                    if version[..len] != [core_protocol::PROTOCOL_VERSION] {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Несовместимая версия хоста. Обновите оба ПК до v3.",
                        ));
                    }
                    let socket = Self::server(raw);
                    *socket.active.write() = Some(Peer::new(host, h)?);
                    return Ok(socket);
                }
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
    /// The responder only installs a pending key. Replaying a first flight
    /// cannot replace the established association.
    pub async fn incoming(
        &self,
        src: SocketAddr,
        token: u64,
        data: &[u8],
        plain: &mut [u8],
    ) -> Option<usize> {
        self.incoming_with_sequence(src, token, data, plain)
            .await
            .map(|(len, _)| len)
    }

    pub async fn incoming_with_sequence(
        &self,
        src: SocketAddr,
        token: u64,
        data: &[u8],
        plain: &mut [u8],
    ) -> Option<(usize, u64)> {
        if data.len() == 52 && data.starts_with(HELLO) {
            let mut h = handshake(token, false).ok()?;
            let mut buf = [0; 128];
            if h.read_message(&data[4..], &mut buf).ok()? != 0 {
                return None;
            }
            buf[..4].copy_from_slice(HELLO);
            let n = h
                .write_message(&[core_protocol::PROTOCOL_VERSION], &mut buf[4..])
                .ok()?;
            *self.pending.lock() = Some(Peer::new(src, h).ok()?);
            let _ = self.raw.send_to(&buf[..n + 4], src).await;
            return None;
        }
        if let Some(peer) = self.confirmed.lock().as_ref().filter(|p| p.addr == src) {
            if let Some(packet) = peer.open(0, data, plain) {
                return Some(packet);
            }
        }
        if let Some(peer) = self.active.read().as_ref().filter(|p| p.addr == src) {
            if let Some(packet) = peer.open(0, data, plain) {
                return Some(packet);
            }
        }
        let mut pending = self.pending.lock();
        let (n, sequence) = pending
            .as_ref()
            .filter(|p| p.addr == src)?
            .open(0, data, plain)?;
        if let Ok(
            core_protocol::ControlMessage::BandwidthTest { .. }
            | core_protocol::ControlMessage::ClientHello(_)
            | core_protocol::ControlMessage::ClientHelloWithRate { .. }
            | core_protocol::ControlMessage::ClientHelloWithSize { .. },
        ) = core_protocol::ControlMessage::from_packet(&plain[..n])
        {
            *self.confirmed.lock() = pending.take();
            return Some((n, sequence));
        }
        None
    }
    pub fn try_accept_session(
        &self,
        src: SocketAddr,
        session_id: u64,
        response: &[u8],
        deadline: std::time::Instant,
    ) -> io::Result<()> {
        let mut active = self.active.write();
        let mut confirmed = self.confirmed.lock();
        let pending = confirmed.as_ref().filter(|p| p.addr == src);
        let peer = pending
            .or_else(|| active.as_ref().filter(|p| p.addr == src))
            .ok_or(io::ErrorKind::NotConnected)?;
        let mut buf = [0; MAX + 24];
        let wire = peer.seal(0, response, &mut buf)?;
        if std::time::Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let sent = self.raw.try_send_to(wire, src)?;
        if sent != wire.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let mut budget = peer.egress.lock();
        if peer.media_session.swap(session_id, Ordering::AcqRel) != session_id {
            *budget = Default::default();
        }
        budget.record(Ok(sent), None)?;
        drop(budget);
        if pending.is_some() {
            *active = confirmed.take();
        }
        Ok(())
    }

    pub fn activate(&self, src: SocketAddr, session_id: u64) {
        let peer = {
            let mut confirmed = self.confirmed.lock();
            if confirmed.as_ref().is_some_and(|p| p.addr == src) {
                confirmed.take()
            } else {
                None
            }
        };
        if let Some(peer) = peer {
            peer.media_session.store(session_id, Ordering::Release);
            *self.active.write() = Some(peer);
        } else if let Some(peer) = self.active.read().as_ref().filter(|p| p.addr == src) {
            if peer.media_session.swap(session_id, Ordering::AcqRel) != session_id {
                *peer.egress.lock() = Default::default();
            }
        }
    }
    pub fn media(&self, raw: std::net::UdpSocket) -> Arc<Media> {
        Arc::new(Media {
            raw,
            active: self.active.clone(),
        })
    }
    pub async fn send_session(
        &self,
        session_id: u64,
        data: &[u8],
        target: SocketAddr,
    ) -> io::Result<usize> {
        let peer = self
            .active
            .read()
            .clone()
            .filter(|p| {
                p.addr == target
                    && session_id != 0
                    && p.media_session.load(Ordering::Acquire) == session_id
            })
            .ok_or(io::ErrorKind::NotConnected)?;
        let mut buf = [0; MAX + 24];
        let sent = self
            .raw
            .send_to(peer.seal(0, data, &mut buf)?, target)
            .await;
        peer.egress.lock().record(sent, None)?;
        Ok(data.len())
    }
    pub async fn send_to(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
        let peer = self
            .active
            .read()
            .clone()
            .filter(|p| p.addr == target)
            .or_else(|| self.confirmed.lock().clone().filter(|p| p.addr == target))
            .ok_or(io::ErrorKind::NotConnected)?;
        let mut buf = [0; MAX + 24];
        let sent = self
            .raw
            .send_to(peer.seal(0, data, &mut buf)?, target)
            .await;
        peer.egress.lock().record(sent, None)?;
        Ok(data.len())
    }
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut wire = [0; MAX + 24];
        loop {
            let (n, src) = self.raw.recv_from(&mut wire).await?;
            if let Some((len, _)) = self
                .active
                .read()
                .as_ref()
                .filter(|p| p.addr == src)
                .and_then(|p| p.open(0, &wire[..n], buf))
            {
                return Ok((len, src));
            }
        }
    }
}
fn outbound_delay(active: &Active) -> Duration {
    active
        .read()
        .as_ref()
        .map(|p| p.egress.lock().delay(std::time::Instant::now()))
        .unwrap_or_default()
}

pub struct Media {
    raw: std::net::UdpSocket,
    active: Active,
}
impl Media {
    pub fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.raw.set_read_timeout(Some(timeout))
    }
    pub fn send_to(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
        let peer = self
            .active
            .read()
            .clone()
            .ok_or(io::ErrorKind::NotConnected)?;
        // An old sender or retransmit may race activation of the next session.
        // Never seal its queued data under the next peer's key.
        let sid = peer.media_session.load(Ordering::Acquire);
        if sid != 0
            && !core_protocol::DatagramHeader::parse(data)
                .is_ok_and(|(header, _)| header.get_session_id() == sid)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut buf = [0; 2072];
        let sent = self.raw.send_to(peer.seal(1, data, &mut buf)?, target);
        let gap = peer.egress.lock().record(sent, Some(data))?;
        if let Some(gap_us) = gap {
            tracing::trace!(gap_us, "audio sent");
        }
        Ok(data.len())
    }
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.recv_from_with_wire_len(buf)
            .map(|(len, src, _)| (len, src))
    }

    pub fn recv_from_with_wire_len(
        &self,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, usize)> {
        let mut wire = [0; 2072];
        let (n, src) = self.raw.recv_from(&mut wire)?;
        let (len, _) = self
            .active
            .read()
            .as_ref()
            .and_then(|p| p.open(1, &wire[..n], buf))
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok((len, src, n))
    }
}
impl crate::sender::Datagram for Media {
    fn wire_overhead(&self) -> usize {
        24
    }
    fn outbound_delay(&self) -> Duration {
        outbound_delay(&self.active)
    }
    fn send_datagram(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
        self.send_to(data, target)
    }
}

#[cfg(test)]
mod pacing_probe;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_peers_exchange_v2_hello_without_v3_extensions() {
        let mut c = handshake(55, true).unwrap();
        let mut h = handshake(55, false).unwrap();
        let mut wire = [0; 512];
        let mut plain = [0; 512];
        let n = c.write_message(&[], &mut wire).unwrap();
        h.read_message(&wire[..n], &mut plain).unwrap();
        let n = h.write_message(&[], &mut wire).unwrap();
        assert_eq!(n, 48);
        assert_eq!(c.read_message(&wire[..n], &mut plain).unwrap(), 0);
        let addr = "127.0.0.1:48001".parse().unwrap();
        let c = Peer::new(addr, c).unwrap();
        let h = Peer::new(addr, h).unwrap();
        let hello = core_protocol::ControlMessage::ClientHello(core_protocol::ClientHello {
            protocol_version: 2,
            ..Default::default()
        });
        let reply = core_protocol::ControlMessage::ServerHello(core_protocol::ServerHello {
            protocol_version: 2,
            session_id: 7,
            ..Default::default()
        });
        for (src, dst, msg) in [(&c, &h, hello), (&h, &c, reply)] {
            let bytes = msg.to_packet().unwrap();
            let data = src.seal(0, &bytes, &mut wire).unwrap();
            let (len, _) = dst.open(0, data, &mut plain).unwrap();
            assert_eq!(
                core_protocol::ControlMessage::from_packet(&plain[..len])
                    .unwrap()
                    .to_packet()
                    .unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    async fn legacy_noise_response_is_not_a_downgrade() {
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = host.local_addr().unwrap();
        let raw = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server = async {
            let mut buf = [0; 128];
            let (n, src) = host.recv_from(&mut buf).await.unwrap();
            let mut h = handshake(55, false).unwrap();
            h.read_message(&buf[4..n], &mut [0; 64]).unwrap();
            let n = h.write_message(&[], &mut buf[4..]).unwrap();
            host.send_to(&buf[..4 + n], src).await.unwrap();
        };
        let (result, ()) = tokio::join!(Control::connect(raw, addr, 55), server);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn encrypted_udp_exchange() {
        let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let addr = host.raw.local_addr().unwrap();
        let other = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client = async {
            let client = Control::connect(other, addr, 55).await.unwrap();
            let hello = core_protocol::ControlMessage::ClientHello(core_protocol::ClientHello {
                client_token: 55,
                ..Default::default()
            });
            client
                .send_to(&hello.to_packet().unwrap(), addr)
                .await
                .unwrap();
            let mut plain = [0; 512];
            let (n, _) = client.recv_from(&mut plain).await.unwrap();
            assert_eq!(&plain[..n], b"ready");
            let (n, _) = client.recv_from(&mut plain).await.unwrap();
            assert_eq!(&plain[..n], b"active");
        };
        let server = async {
            let mut wire = [0; 512];
            let mut plain = [0; 512];
            loop {
                let (n, from) = host.raw.recv_from(&mut wire).await.unwrap();
                if let Some(n) = host.incoming(from, 55, &wire[..n], &mut plain).await {
                    assert!(matches!(
                        core_protocol::ControlMessage::from_packet(&plain[..n]),
                        Ok(core_protocol::ControlMessage::ClientHello(_))
                    ));
                    host.raw.writable().await.unwrap();
                    let now = std::time::Instant::now();
                    assert_eq!(
                        host.try_accept_session(from, 41, b"expired", now)
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::TimedOut
                    );
                    assert!(host.active.read().is_none());
                    assert!(host.confirmed.lock().is_some());
                    host.try_accept_session(from, 42, b"ready", now + Duration::from_secs(2))
                        .unwrap();
                    let media = host.media(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
                    let stale = core_protocol::DatagramHeader::new_hole_punch(41);
                    assert_eq!(
                        media.send_to(stale.as_bytes(), from).unwrap_err().kind(),
                        io::ErrorKind::InvalidData
                    );
                    assert!(host.send_session(41, b"stale", from).await.is_err());
                    assert_eq!(host.set_outbound_rate(1000).control, 5 + 24);
                    host.send_session(42, b"active", from).await.unwrap();
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client, server);
        })
        .await
        .unwrap();
    }
    #[test]
    fn noise_lanes_and_replay() {
        let addr = "127.0.0.1:42".parse().unwrap();
        let mut c = handshake(42, true).unwrap();
        let mut h = handshake(42, false).unwrap();
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let n = c.write_message(&[], &mut wire).unwrap();
        assert!(handshake(43, false)
            .unwrap()
            .read_message(&wire[..n], &mut plain)
            .is_err());
        h.read_message(&wire[..n], &mut plain).unwrap();
        let n = h.write_message(&[], &mut wire).unwrap();
        c.read_message(&wire[..n], &mut plain).unwrap();
        let (c, h) = (Peer::new(addr, c).unwrap(), Peer::new(addr, h).unwrap());
        for lane in [0, 1] {
            let data = c.seal(lane, b"hello", &mut wire).unwrap();
            let mut corrupt = data.to_vec();
            corrupt[9] ^= 1;
            assert_eq!(h.open(lane, &corrupt, &mut plain), None);
            assert_eq!(h.open(1 - lane, data, &mut plain), None);
            assert_eq!(h.open(lane, data, &mut plain), Some((5, 0)));
            assert_eq!(&plain[..5], b"hello");
            assert_eq!(h.open(lane, data, &mut plain), None);
        }
    }
}
