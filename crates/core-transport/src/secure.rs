//! One Noise association per connection. Even nonces identify control/input,
//! odd nonces identify media. Each lane has its own replay window.
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

const HELLO: &[u8; 4] = b"RWN2";
const MAX: usize = 8192;
const NOISE_OVERHEAD: usize = 24;
const CONTROL_MAX_WIRE: usize = MAX + NOISE_OVERHEAD;
const MEDIA_MAX_PAYLOAD: usize = 2048;
const MEDIA_MAX_WIRE: usize =
    core_protocol::DatagramHeader::SIZE + MEDIA_MAX_PAYLOAD + NOISE_OVERHEAD;

const REPLAY_WINDOW_WORDS: usize = 32;
const REPLAY_WINDOW_SIZE: u64 = (REPLAY_WINDOW_WORDS * 64) as u64;

const MAX_PENDING_PEERS: usize = 16;
const MAX_PENDING_PER_SRC: usize = 2;
const PENDING_TTL: Duration = Duration::from_secs(15);

const HELLO_GLOBAL_BURST: u32 = 16;
const HELLO_GLOBAL_REFILL: Duration = Duration::from_millis(50);
const HELLO_SRC_BURST: u32 = 2;
const HELLO_SRC_REFILL: Duration = Duration::from_millis(200);
const MAX_TRACKED_HELLO_SRCS: usize = 64;

fn same_peer_ip(a: IpAddr, b: IpAddr) -> bool {
    a.to_canonical() == b.to_canonical()
}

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

struct Window {
    initialized: bool,
    top: u64,
    words: [u64; REPLAY_WINDOW_WORDS],
}
impl Default for Window {
    fn default() -> Self {
        Self {
            initialized: false,
            top: 0,
            words: [0; REPLAY_WINDOW_WORDS],
        }
    }
}
impl Window {
    fn bit_pos(n: u64) -> (usize, u64) {
        let idx = (n as usize) & (REPLAY_WINDOW_SIZE as usize - 1);
        (idx >> 6, 1u64 << (idx & 63))
    }

    fn is_set(&self, n: u64) -> bool {
        let (word, mask) = Self::bit_pos(n);
        (self.words[word] & mask) != 0
    }

    fn set(&mut self, n: u64) {
        let (word, mask) = Self::bit_pos(n);
        self.words[word] |= mask;
    }

    fn clear(&mut self, n: u64) {
        let (word, mask) = Self::bit_pos(n);
        self.words[word] &= !mask;
    }

    /// Read-only replay check safe to call before AEAD authentication.
    fn would_accept(&self, n: u64) -> bool {
        if !self.initialized || n > self.top {
            return true;
        }
        let delta = self.top - n;
        delta < REPLAY_WINDOW_SIZE && !self.is_set(n)
    }

    /// Mutates the sliding window; call only after AEAD authentication succeeds.
    fn accept(&mut self, n: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.top = n;
            self.words = [0; REPLAY_WINDOW_WORDS];
            self.set(n);
            return true;
        }
        if n > self.top {
            let advance = n - self.top;
            if advance >= REPLAY_WINDOW_SIZE {
                self.words = [0; REPLAY_WINDOW_WORDS];
            } else {
                let mut offset = 1u64;
                while offset <= advance {
                    self.clear(self.top + offset);
                    offset += 1;
                }
            }
            self.top = n;
            self.set(n);
            return true;
        }
        let delta = self.top - n;
        if delta >= REPLAY_WINDOW_SIZE || self.is_set(n) {
            return false;
        }
        self.set(n);
        true
    }
}

struct TokenBucket {
    tokens: u32,
    burst: u32,
    refill: Duration,
    last_refill: Instant,
}
impl TokenBucket {
    fn new(burst: u32, refill: Duration, now: Instant) -> Self {
        Self {
            tokens: burst,
            burst,
            refill,
            last_refill: now,
        }
    }

    fn refill_at(&mut self, now: Instant) {
        if now <= self.last_refill {
            return;
        }
        let elapsed_nanos = now.duration_since(self.last_refill).as_nanos();
        let step_nanos = self.refill.as_nanos();
        let gained = (elapsed_nanos / step_nanos).min(u128::from(self.burst)) as u32;
        if gained > 0 {
            self.tokens = self.tokens.saturating_add(gained).min(self.burst);
            let consumed = step_nanos.saturating_mul(u128::from(gained));
            let advance = Duration::from_nanos(consumed.min(u128::from(u64::MAX)) as u64);
            self.last_refill = (self.last_refill + advance).min(now);
        }
    }

    fn has_token(&mut self, now: Instant) -> bool {
        self.refill_at(now);
        self.tokens > 0
    }

    fn consume(&mut self) {
        self.tokens = self.tokens.saturating_sub(1);
    }
}

struct PendingEntry {
    src: SocketAddr,
    e_pub: [u8; 32],
    created_at: Instant,
    peer: Arc<Peer>,
}

struct SrcRateState {
    src: SocketAddr,
    bucket: TokenBucket,
    last_seen: Instant,
}

#[derive(Default)]
struct PendingPool {
    entries: Vec<PendingEntry>,
    global: Option<TokenBucket>,
    src_limits: Vec<SrcRateState>,
}
impl PendingPool {
    fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.created_at) < PENDING_TTL);
        self.src_limits
            .retain(|state| now.saturating_duration_since(state.last_seen) < PENDING_TTL);
    }

    fn allow_hello(&mut self, src: SocketAddr, e_pub: [u8; 32], now: Instant) -> bool {
        self.prune_expired(now);
        if self
            .entries
            .iter()
            .any(|entry| entry.src == src && entry.e_pub == e_pub)
        {
            return false;
        }
        let global = self
            .global
            .get_or_insert_with(|| TokenBucket::new(HELLO_GLOBAL_BURST, HELLO_GLOBAL_REFILL, now));
        let src_idx = if let Some(idx) = self.src_limits.iter().position(|s| s.src == src) {
            idx
        } else {
            if self.src_limits.len() >= MAX_TRACKED_HELLO_SRCS {
                if let Some((oldest_idx, _)) = self
                    .src_limits
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| s.last_seen)
                {
                    self.src_limits.swap_remove(oldest_idx);
                }
            }
            self.src_limits.push(SrcRateState {
                src,
                bucket: TokenBucket::new(HELLO_SRC_BURST, HELLO_SRC_REFILL, now),
                last_seen: now,
            });
            self.src_limits.len() - 1
        };
        let src_state = &mut self.src_limits[src_idx];
        src_state.last_seen = now;
        if !src_state.bucket.has_token(now) {
            return false;
        }
        if !global.has_token(now) {
            return false;
        }
        src_state.bucket.consume();
        global.consume();
        true
    }

    fn insert(&mut self, src: SocketAddr, e_pub: [u8; 32], peer: Arc<Peer>, now: Instant) {
        self.prune_expired(now);
        if self
            .entries
            .iter()
            .any(|entry| entry.src == src && entry.e_pub == e_pub)
        {
            return;
        }
        let src_count = self.entries.iter().filter(|e| e.src == src).count();
        if src_count >= MAX_PENDING_PER_SRC {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.src == src)
                .min_by_key(|(_, e)| e.created_at)
            {
                self.entries.remove(oldest_idx);
            }
        } else if self.entries.len() >= MAX_PENDING_PEERS {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.created_at)
            {
                self.entries.remove(oldest_idx);
            }
        }
        self.entries.push(PendingEntry {
            src,
            e_pub,
            created_at: now,
            peer,
        });
    }

    fn candidates_for(&self, src: SocketAddr) -> [Option<Arc<Peer>>; MAX_PENDING_PER_SRC] {
        let mut out = [const { None }; MAX_PENDING_PER_SRC];
        let mut idx = 0;
        for entry in self.entries.iter().rev() {
            if entry.src == src {
                out[idx] = Some(Arc::clone(&entry.peer));
                idx += 1;
                if idx == MAX_PENDING_PER_SRC {
                    break;
                }
            }
        }
        out
    }

    fn take_if_ptr_eq(&mut self, peer: &Arc<Peer>) -> Option<Arc<Peer>> {
        let pos = self
            .entries
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.peer, peer))?;
        Some(self.entries.remove(pos).peer)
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
        if data.len() > buf.len().saturating_sub(NOISE_OVERHEAD) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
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
    fn open_with<F>(
        &self,
        lane: usize,
        data: &[u8],
        buf: &mut [u8],
        decrypt: F,
    ) -> Option<(usize, u64)>
    where
        F: FnOnce(u64, &[u8], &mut [u8]) -> Option<usize>,
    {
        // Reject 0-byte plaintext because control dispatch indexes byte 0 directly.
        if data.len() <= NOISE_OVERHEAD || data.len() - NOISE_OVERHEAD > buf.len() {
            return None;
        }
        let nonce = u64::from_be_bytes(data[..8].try_into().ok()?);
        if nonce % 2 != lane as u64 {
            return None;
        }
        let sequence = nonce / 2;
        if !self.rx[lane].lock().would_accept(sequence) {
            return None;
        }
        let n = decrypt(nonce, &data[8..], buf)?;
        self.rx[lane]
            .lock()
            .accept(sequence)
            .then_some((n, sequence))
    }
    fn open(&self, lane: usize, data: &[u8], buf: &mut [u8]) -> Option<(usize, u64)> {
        self.open_with(lane, data, buf, |nonce, payload, out| {
            self.state.read_message(nonce, payload, out).ok()
        })
    }
}
type Active = Arc<RwLock<Option<Arc<Peer>>>>;
// Lock ordering invariant: `active` -> `confirmed` -> `pending` -> `egress`.
// Receive paths never hold any lock while running AEAD decryption or message parsing.
pub struct Control {
    pub raw: Arc<UdpSocket>,
    active: Active,
    pending: Mutex<PendingPool>,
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

    async fn connect_with_send<F, Fut>(
        raw: Arc<UdpSocket>,
        host: SocketAddr,
        token: u64,
        mut send_fn: F,
    ) -> io::Result<Self>
    where
        F: FnMut(Arc<UdpSocket>, Vec<u8>, SocketAddr) -> Fut,
        Fut: std::future::Future<Output = io::Result<usize>>,
    {
        let mut buf = [0; 256];
        let mut last_err = io::Error::from(io::ErrorKind::TimedOut);
        for _ in 0..4 {
            let mut h = handshake(token, true)?;
            buf[..4].copy_from_slice(HELLO);
            let n = h
                .write_message(&[], &mut buf[4..])
                .map_err(io::Error::other)?;
            if let Err(err) = send_fn(Arc::clone(&raw), buf[..n + 4].to_vec(), host).await {
                last_err = err;
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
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
            last_err = io::Error::from(io::ErrorKind::TimedOut);
        }
        Err(last_err)
    }

    pub async fn connect(raw: Arc<UdpSocket>, host: SocketAddr, token: u64) -> io::Result<Self> {
        Self::connect_with_send(raw, host, token, |socket, bytes, target| async move {
            socket.send_to(&bytes, target).await
        })
        .await
    }
    /// The responder only installs a pending key. Replaying a first flight
    /// cannot replace the established association or evict other pending clients.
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

    async fn incoming_at(
        &self,
        src: SocketAddr,
        token: u64,
        data: &[u8],
        plain: &mut [u8],
        now: Instant,
    ) -> Option<(usize, u64)> {
        if data.len() == 52 && data.starts_with(HELLO) {
            let mut e_pub = [0u8; 32];
            e_pub.copy_from_slice(&data[4..36]);
            if !self.pending.lock().allow_hello(src, e_pub, now) {
                return None;
            }
            let mut h = handshake(token, false).ok()?;
            let mut buf = [0; 128];
            if h.read_message(&data[4..], &mut buf).ok()? != 0 {
                return None;
            }
            buf[..4].copy_from_slice(HELLO);
            let n = h
                .write_message(&[core_protocol::PROTOCOL_VERSION], &mut buf[4..])
                .ok()?;
            let peer = Peer::new(src, h).ok()?;
            self.pending.lock().insert(src, e_pub, peer, now);
            let _ = self.raw.send_to(&buf[..n + 4], src).await;
            return None;
        }
        let confirmed_peer = self
            .confirmed
            .lock()
            .as_ref()
            .filter(|p| p.addr == src)
            .cloned();
        if let Some(peer) = confirmed_peer {
            if let Some(packet) = peer.open(0, data, plain) {
                return Some(packet);
            }
        }
        let active_peer = self
            .active
            .read()
            .as_ref()
            .filter(|p| p.addr == src)
            .cloned();
        if let Some(peer) = active_peer {
            if let Some(packet) = peer.open(0, data, plain) {
                return Some(packet);
            }
        }
        let candidates = self.pending.lock().candidates_for(src);
        for peer in candidates.into_iter().flatten() {
            let Some((n, sequence)) = peer.open(0, data, plain) else {
                continue;
            };
            if let Ok(
                core_protocol::ControlMessage::BandwidthTest { .. }
                | core_protocol::ControlMessage::ClientHello(_)
                | core_protocol::ControlMessage::ClientHelloWithRate { .. }
                | core_protocol::ControlMessage::ClientHelloWithSize { .. },
            ) = core_protocol::ControlMessage::from_packet(&plain[..n])
            {
                let mut confirmed = self.confirmed.lock();
                let mut pending = self.pending.lock();
                if let Some(promoted) = pending.take_if_ptr_eq(&peer) {
                    *confirmed = Some(promoted);
                    return Some((n, sequence));
                }
            }
        }
        None
    }

    pub async fn incoming_with_sequence(
        &self,
        src: SocketAddr,
        token: u64,
        data: &[u8],
        plain: &mut [u8],
    ) -> Option<(usize, u64)> {
        self.incoming_at(src, token, data, plain, Instant::now())
            .await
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
        let mut buf = [0; CONTROL_MAX_WIRE];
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
        let mut active = self.active.write();
        let mut confirmed = self.confirmed.lock();
        if confirmed.as_ref().is_some_and(|p| p.addr == src) {
            if let Some(peer) = confirmed.take() {
                peer.media_session.store(session_id, Ordering::Release);
                *active = Some(peer);
            }
        } else if let Some(peer) = active.as_ref().filter(|p| p.addr == src) {
            if peer.media_session.swap(session_id, Ordering::AcqRel) != session_id {
                *peer.egress.lock() = Default::default();
            }
        }
    }

    pub fn clear_active(&self) {
        *self.active.write() = None;
    }

    pub fn clear_confirmed(&self) {
        *self.confirmed.lock() = None;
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
        let mut buf = [0; CONTROL_MAX_WIRE];
        let sent = self
            .raw
            .send_to(peer.seal(0, data, &mut buf)?, target)
            .await;
        peer.egress.lock().record(sent, None)?;
        Ok(data.len())
    }
    pub async fn send_to(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
        // Match `incoming_with_sequence` priority so pre-activation replies to a
        // reconnecting peer at the same address use the new confirmed key.
        // Drop the `confirmed` guard before locking `active` to keep lock ordering acyclic.
        let confirmed = self.confirmed.lock().clone().filter(|p| p.addr == target);
        let peer = match confirmed {
            Some(peer) => peer,
            None => self
                .active
                .read()
                .clone()
                .filter(|p| p.addr == target)
                .ok_or(io::ErrorKind::NotConnected)?,
        };
        let mut buf = [0; CONTROL_MAX_WIRE];
        let sent = self
            .raw
            .send_to(peer.seal(0, data, &mut buf)?, target)
            .await;
        peer.egress.lock().record(sent, None)?;
        Ok(data.len())
    }
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut wire = [0; CONTROL_MAX_WIRE];
        loop {
            let (n, src) = self.raw.recv_from(&mut wire).await?;
            let peer = self
                .active
                .read()
                .as_ref()
                .filter(|p| p.addr == src)
                .cloned();
            if let Some((len, _)) = peer.and_then(|p| p.open(0, &wire[..n], buf)) {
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
        let sid = peer.media_session.load(Ordering::Acquire);
        if sid == 0 {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if !same_peer_ip(target.ip(), peer.addr.ip()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // An old sender or retransmit may race activation of the next session.
        // Never seal its queued data under the next peer's key.
        if !core_protocol::DatagramHeader::parse(data)
            .is_ok_and(|(header, _)| header.get_session_id() == sid)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut buf = [0; MEDIA_MAX_WIRE];
        let sent = self.raw.send_to(peer.seal(1, data, &mut buf)?, target);
        let gap = peer.egress.lock().record(sent, Some(data))?;
        if let Some(gap_us) = gap {
            tracing::trace!(gap_us, "audio sent");
        }
        // Return plaintext length as required by `crate::sender::Datagram::send_datagram`.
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
        let mut wire = [0; MEDIA_MAX_WIRE];
        let (n, src) = self.raw.recv_from(&mut wire)?;
        let peer = self
            .active
            .read()
            .clone()
            .ok_or(io::ErrorKind::InvalidData)?;
        if !same_peer_ip(src.ip(), peer.addr.ip()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (len, _) = peer
            .open(1, &wire[..n], buf)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok((len, src, n))
    }
}
impl crate::sender::Datagram for Media {
    fn wire_overhead(&self) -> usize {
        NOISE_OVERHEAD
    }
    fn outbound_kbps(&self) -> u32 {
        self.active
            .read()
            .as_ref()
            .map_or(0, |p| p.egress.lock().rate)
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

    fn make_pair(addr: SocketAddr) -> (Arc<Peer>, Arc<Peer>) {
        let mut c = handshake(42, true).unwrap();
        let mut h = handshake(42, false).unwrap();
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let n = c.write_message(&[], &mut wire).unwrap();
        h.read_message(&wire[..n], &mut plain).unwrap();
        let n = h.write_message(&[], &mut wire).unwrap();
        c.read_message(&wire[..n], &mut plain).unwrap();
        (Peer::new(addr, c).unwrap(), Peer::new(addr, h).unwrap())
    }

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
        let (c, h) = make_pair(addr);
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let mut init = handshake(42, true).unwrap();
        let n = init.write_message(&[], &mut wire).unwrap();
        assert!(handshake(43, false)
            .unwrap()
            .read_message(&wire[..n], &mut plain)
            .is_err());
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

    #[test]
    fn replay_precheck_skips_decrypt_and_forged_high_nonce_does_not_poison() {
        let addr = "127.0.0.1:42".parse().unwrap();
        let (c, h) = make_pair(addr);
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let data = c.seal(1, b"frame", &mut wire).unwrap().to_vec();

        let mut decrypt_calls = 0usize;
        assert_eq!(
            h.open_with(1, &data, &mut plain, |nonce, payload, out| {
                decrypt_calls += 1;
                h.state.read_message(nonce, payload, out).ok()
            }),
            Some((5, 0))
        );
        assert_eq!(decrypt_calls, 1);

        // Replay must be rejected before invoking AEAD decryption
        assert_eq!(
            h.open_with(1, &data, &mut plain, |nonce, payload, out| {
                decrypt_calls += 1;
                h.state.read_message(nonce, payload, out).ok()
            }),
            None
        );
        assert_eq!(decrypt_calls, 1);

        // Forged high nonce fails authentication and must not advance the window
        let mut forged = data.clone();
        let forged_nonce: u64 = 10_000 * 2 + 1;
        forged[..8].copy_from_slice(&forged_nonce.to_be_bytes());
        assert_eq!(h.open(1, &forged, &mut plain), None);
        assert_eq!(h.rx[1].lock().top, 0);

        // Legitimate sequence 1 is still accepted after forged high nonce
        let next = c.seal(1, b"next!", &mut wire).unwrap().to_vec();
        assert_eq!(h.open(1, &next, &mut plain), Some((5, 1)));

        // Advance window past 2048 so sequence 0 becomes stale before decrypt
        let mut w = Window::default();
        assert!(w.accept(0));
        assert!(w.accept(2500));
        assert!(!w.would_accept(0));
        let mut stale_calls = 0usize;
        *h.rx[1].lock() = w;
        assert_eq!(
            h.open_with(1, &data, &mut plain, |nonce, payload, out| {
                stale_calls += 1;
                h.state.read_message(nonce, payload, out).ok()
            }),
            None
        );
        assert_eq!(stale_calls, 0);
    }

    #[test]
    fn replay_window_handles_large_reordering_and_boundary() {
        let mut w = Window::default();
        assert!(w.would_accept(0));
        assert!(w.accept(1000));
        assert!(w.accept(0));
        assert!(!w.accept(0));
        assert!(w.accept(512));
        assert!(!w.accept(512));
        assert!(w.accept(2047));
        assert!(w.accept(1));
        assert!(!w.accept(1));
        assert!(w.accept(2048));
        assert!(!w.would_accept(0));
        assert!(!w.accept(0));
        assert!(w.accept(1024));
        assert!(!w.accept(1024));
        assert!(w.accept(5000));
        assert!(!w.accept(2952));
        assert!(w.accept(2953));
        assert!(!w.accept(2953));
    }

    #[tokio::test]
    async fn send_to_prefers_confirmed_peer_and_clear_methods_drop_state() {
        let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let client_raw = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_raw.local_addr().unwrap();

        let (old_client, old_host) = make_pair(client_addr);
        let (new_client, new_host) = make_pair(client_addr);
        *host.active.write() = Some(old_host);
        *host.confirmed.lock() = Some(new_host);

        host.send_to(b"new-key", client_addr).await.unwrap();
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let (n, _) = client_raw.recv_from(&mut wire).await.unwrap();
        assert!(old_client.open(0, &wire[..n], &mut plain).is_none());
        assert_eq!(new_client.open(0, &wire[..n], &mut plain), Some((7, 0)));
        assert_eq!(&plain[..7], b"new-key");

        host.activate(client_addr, 99);
        assert!(host.confirmed.lock().is_none());
        assert_eq!(
            host.active
                .read()
                .as_ref()
                .unwrap()
                .media_session
                .load(Ordering::Acquire),
            99
        );

        host.clear_active();
        assert!(host.active.read().is_none());
        assert_eq!(
            host.send_to(b"gone", client_addr).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );

        let (_, c_host) = make_pair(client_addr);
        *host.confirmed.lock() = Some(c_host);
        host.clear_confirmed();
        assert!(host.confirmed.lock().is_none());
    }

    #[tokio::test]
    async fn pending_pool_isolates_foreign_hellos_and_rate_limits() {
        let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let legit_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let other_addr: SocketAddr = "127.0.0.1:41002".parse().unwrap();
        let now = Instant::now();

        let make_hello = || {
            let mut c = handshake(55, true).unwrap();
            let mut pkt = [0u8; 52];
            pkt[..4].copy_from_slice(HELLO);
            let n = c.write_message(&[], &mut pkt[4..]).unwrap();
            assert_eq!(n, 48);
            (c, pkt)
        };

        let (_, legit_pkt) = make_hello();
        let mut plain = [0u8; 256];
        assert!(host
            .incoming_at(legit_addr, 55, &legit_pkt, &mut plain, now)
            .await
            .is_none());
        assert_eq!(host.pending.lock().entries.len(), 1);

        // Exact replay of first flight is rejected without growing pool
        assert!(!host.pending.lock().allow_hello(
            legit_addr,
            legit_pkt[4..36].try_into().unwrap(),
            now + Duration::from_secs(1)
        ));

        // Same source cannot exceed per-source burst within refill window
        let (_, flood1) = make_hello();
        let (_, flood2) = make_hello();
        assert!(host.pending.lock().allow_hello(
            legit_addr,
            flood1[4..36].try_into().unwrap(),
            now
        ));
        assert!(!host.pending.lock().allow_hello(
            legit_addr,
            flood2[4..36].try_into().unwrap(),
            now
        ));

        // Foreign HELLOs do not evict the legitimate pending client
        let (_, other_pkt) = make_hello();
        assert!(host
            .incoming_at(other_addr, 55, &other_pkt, &mut plain, now)
            .await
            .is_none());
        let legit_candidates = host.pending.lock().candidates_for(legit_addr);
        assert!(legit_candidates[0].is_some());
        let other_candidates = host.pending.lock().candidates_for(other_addr);
        assert!(other_candidates[0].is_some());

        // Pool caps per-source entries at MAX_PENDING_PER_SRC even across multiple refills
        for i in 1..=5u64 {
            let (_, pkt) = make_hello();
            let t = now + Duration::from_secs(i);
            let _ = host.incoming_at(other_addr, 55, &pkt, &mut plain, t).await;
        }
        let other_count = host
            .pending
            .lock()
            .entries
            .iter()
            .filter(|e| e.src == other_addr)
            .count();
        assert_eq!(other_count, MAX_PENDING_PER_SRC);
    }

    #[tokio::test]
    async fn receive_open_does_not_hold_control_locks() {
        let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let addr: SocketAddr = "127.0.0.1:42000".parse().unwrap();
        let (c, h) = make_pair(addr);
        *host.active.write() = Some(h);
        let mut wire = [0; 128];
        let mut plain = [0; 128];
        let pkt = c.seal(0, b"ping", &mut wire).unwrap().to_vec();

        let peer = host.active.read().clone().unwrap();
        let res = peer.open_with(0, &pkt, &mut plain, |nonce, payload, out| {
            // Must be able to acquire write/exclusive locks on Control while decrypting
            assert!(host.active.try_write().is_some());
            assert!(host.confirmed.try_lock().is_some());
            assert!(host.pending.try_lock().is_some());
            peer.state.read_message(nonce, payload, out).ok()
        });
        assert_eq!(res, Some((4, 0)));
    }

    #[tokio::test]
    async fn media_enforces_session_id_peer_ip_and_full_payload_size() {
        let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let client_raw_rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_addr = client_raw_rx.local_addr().unwrap();
        let (c, h) = make_pair(client_addr);
        *host.active.write() = Some(h);

        let host_media = host.media(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let client_ctrl = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        *client_ctrl.active.write() = Some(c);
        client_ctrl.activate(client_addr, 0);
        let client_media = client_ctrl.media(client_raw_rx);

        // Unactivated session (sid == 0) must be rejected on send
        let header = core_protocol::DatagramHeader::new(
            0,
            core_protocol::ChannelId::Video,
            0,
            1,
            0,
            1,
            0,
            4,
        );
        let mut pkt = header.as_bytes().to_vec();
        pkt.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(
            host_media.send_to(&pkt, client_addr).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );

        host.activate(client_addr, 77);
        client_ctrl.activate(client_addr, 77);

        // Mismatched destination IP must be rejected
        let wrong_ip: SocketAddr = "127.0.0.2:48001".parse().unwrap();
        let valid_header = core_protocol::DatagramHeader::new(
            77,
            core_protocol::ChannelId::Video,
            0,
            1,
            0,
            1,
            0,
            MEDIA_MAX_PAYLOAD as u16,
        );
        let mut full_pkt = valid_header.as_bytes().to_vec();
        full_pkt.resize(full_pkt.len() + MEDIA_MAX_PAYLOAD, 0x5A);
        assert_eq!(
            host_media.send_to(&full_pkt, wrong_ip).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Full 40 + 2048 byte plaintext must fit without truncation
        assert_eq!(
            host_media.send_to(&full_pkt, client_addr).unwrap(),
            full_pkt.len()
        );
        let mut recv_buf = [0u8; 2200];
        let (len, _, wire_len) = client_media.recv_from_with_wire_len(&mut recv_buf).unwrap();
        assert_eq!(len, full_pkt.len());
        assert_eq!(wire_len, MEDIA_MAX_WIRE);
        assert_eq!(&recv_buf[..len], &full_pkt[..]);

        // Packet from mismatched source IP must be rejected before decryption
        let wrong_sender = std::net::UdpSocket::bind("127.0.0.2:0").unwrap();
        wrong_sender
            .send_to(&[0u8; 64], client_media.raw.local_addr().unwrap())
            .unwrap();
        client_media
            .set_read_timeout(Duration::from_millis(50))
            .unwrap();
        assert_eq!(
            client_media.recv_from(&mut recv_buf).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // IPv4-mapped IPv6 compares equal canonically
        assert!(same_peer_ip(
            "127.0.0.1".parse().unwrap(),
            "::ffff:127.0.0.1".parse().unwrap()
        ));

        // Oversized seal input returns InvalidInput without panicking
        let mut small_buf = [0u8; 32];
        assert_eq!(
            host.active
                .read()
                .as_ref()
                .unwrap()
                .seal(1, &[0u8; 16], &mut small_buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn connect_retries_past_transient_send_error() {
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = host.local_addr().unwrap();
        let raw = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server = async {
            let mut buf = [0; 128];
            let (n, src) = host.recv_from(&mut buf).await.unwrap();
            let mut h = handshake(55, false).unwrap();
            h.read_message(&buf[4..n], &mut [0; 64]).unwrap();
            let n = h
                .write_message(&[core_protocol::PROTOCOL_VERSION], &mut buf[4..])
                .unwrap();
            host.send_to(&buf[..4 + n], src).await.unwrap();
        };
        let mut attempts = 0usize;
        let client = Control::connect_with_send(raw, addr, 55, |sock, bytes, target| {
            attempts += 1;
            let fail = attempts == 1;
            async move {
                if fail {
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                } else {
                    sock.send_to(&bytes, target).await
                }
            }
        });
        let (result, ()) = tokio::join!(client, server);
        assert!(result.is_ok());
        assert_eq!(attempts, 2);
    }

    #[test]
    #[ignore = "micro-benchmark for Noise seal/open throughput"]
    fn noise_seal_open_throughput_probe() {
        let addr = "127.0.0.1:48002".parse().unwrap();
        let (c, h) = make_pair(addr);
        let payload = [0xA5u8; 1200];
        let mut wire = [0u8; MEDIA_MAX_WIRE];
        let mut plain = [0u8; MEDIA_MAX_PAYLOAD + 64];
        let iters = 50_000usize;
        let start = Instant::now();
        for i in 0..iters {
            let sealed = c
                .seal(1, std::hint::black_box(&payload), &mut wire)
                .unwrap();
            let (len, seq) = h.open(1, std::hint::black_box(sealed), &mut plain).unwrap();
            assert_eq!(len, payload.len());
            assert_eq!(seq, i as u64);
            if i == 0 || i + 1 == iters {
                assert_eq!(&plain[..len], &payload);
            }
        }
        let elapsed = start.elapsed();
        let mib = (payload.len() * iters) as f64 / (1024.0 * 1024.0);
        let ns_per_pkt = elapsed.as_nanos() / iters as u128;
        println!(
            "seal+open {iters} x {} B in {:?} ({:.1} MiB/s, {} ns/pkt)",
            payload.len(),
            elapsed,
            mib / elapsed.as_secs_f64(),
            ns_per_pkt,
        );
    }
}
