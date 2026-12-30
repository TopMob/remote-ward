//! Authenticated downlink measurement on the peer control socket.
//! No application session or desktop data is required. Each step is requested
//! separately, so a slow link does not receive the rest of the ramp.
use crate::secure::Control;
use core_protocol::ControlMessage;
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::UdpSocket,
    time::{timeout_at, Instant},
};

const RATES: [u32; 9] = [1, 3, 6, 10, 20, 35, 50, 75, 100];
const MS: u64 = 360;
const LEN: usize = 1100;
const MAGIC: &[u8; 4] = b"RWB2";
const MAX_TRANSIENT_RETRIES: usize = 16;

fn is_transient_send_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(10055) {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(105) {
        return true;
    }
    false
}

fn packets(step: u8) -> Option<usize> {
    Some(RATES.get(step as usize).copied()? as usize * MS as usize * 1000 / (8 * LEN))
}

async fn send_step_with<F, Fut>(step: u8, mut send_fn: F) -> io::Result<()>
where
    F: FnMut([u8; LEN]) -> Fut,
    Fut: std::future::Future<Output = io::Result<usize>>,
{
    let count = packets(step).ok_or(io::ErrorKind::InvalidInput)?;
    let _timer = crate::ScopedTimerPeriod::set(1);
    let mut payload = [0; LEN];
    payload[..4].copy_from_slice(MAGIC);
    payload[4] = step;
    let start = Instant::now();
    let deadline = start + Duration::from_millis(MS + 100);
    'outer: for i in 0..count {
        let due = start + Duration::from_nanos(i as u64 * MS * 1_000_000 / count as u64);
        if due > Instant::now() {
            tokio::time::sleep_until(due).await;
        }
        if Instant::now() > deadline {
            break;
        }
        payload[5..7].copy_from_slice(&(i as u16).to_be_bytes());
        let mut attempts = 0usize;
        loop {
            match send_fn(payload).await {
                Ok(_) => break,
                Err(err) if is_transient_send_error(&err) => {
                    attempts += 1;
                    if attempts >= MAX_TRANSIENT_RETRIES || Instant::now() > deadline {
                        break 'outer;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

pub async fn send_step(socket: Arc<Control>, addr: SocketAddr, step: u8) -> io::Result<()> {
    send_step_with(step, |payload| {
        let socket = Arc::clone(&socket);
        async move { socket.send_to(&payload, addr).await }
    })
    .await
}

#[derive(Clone, Debug)]
pub struct Measurement {
    pub mbps: f64,
    pub recommended_mbps: u32,
    pub loss_percent: f64,
}
impl Measurement {
    fn sustainable(&self, target: u32) -> bool {
        self.loss_percent <= 2. && self.mbps >= f64::from(target) * 0.9
    }
}
fn evaluate(count: usize, received: usize, elapsed: Duration) -> Measurement {
    let mbps = (received * LEN * 8) as f64 / elapsed.as_secs_f64().max(MS as f64 / 1000.) / 1e6;
    Measurement {
        mbps,
        loss_percent: 100. * (1. - received as f64 / count as f64),
        recommended_mbps: ((mbps * 0.8) as u32).clamp(1, 100),
    }
}
pub async fn measure(endpoint: &str, token: u64) -> Result<Measurement, String> {
    let peers = tokio::net::lookup_host(endpoint)
        .await
        .map_err(|e| e.to_string())?
        .collect::<Vec<_>>();
    let addr = peers
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| peers.first().copied())
        .ok_or("Нет адреса хоста")?;
    let raw = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await
    .map_err(|e| e.to_string())?;
    crate::optimize_udp_socket(&raw);
    let sock = Control::connect(Arc::new(raw), addr, token)
        .await
        .map_err(|_| "Проверьте адрес хоста и токен")?;
    let mut best = None;
    for step in 0..RATES.len() as u8 {
        let count = packets(step).unwrap();
        let request = ControlMessage::BandwidthTest { step }
            .to_packet()
            .map_err(|e| e.to_string())?;
        sock.send_to(&request, addr)
            .await
            .map_err(|e| e.to_string())?;
        let mut buf = [0; LEN];
        let mut seen = vec![false; count];
        let mut got = 0;
        let mut first = None;
        let mut last = Instant::now();
        let mut deadline = last + Duration::from_secs(2);
        while got < count {
            let Ok(Ok((LEN, _))) = timeout_at(deadline, sock.recv_from(&mut buf)).await else {
                break;
            };
            if &buf[..4] != MAGIC || buf[4] != step {
                continue;
            }
            let idx = u16::from_be_bytes([buf[5], buf[6]]) as usize;
            if idx >= count || seen[idx] {
                continue;
            }
            seen[idx] = true;
            got += 1;
            last = Instant::now();
            if first.is_none() {
                first = Some(last);
                deadline = last + Duration::from_millis(MS + 150);
            }
        }
        let Some(start) = first else {
            break;
        };
        let m = evaluate(count, got, last - start);
        if !m.sustainable(RATES[step as usize]) {
            if best.is_none() {
                return Err(format!("Даже 1 Мбит/с нестабильно. Получено {:.2} Мбит/с, потери {:.1}%. Проверьте сеть и повторите тест.", m.mbps, m.loss_percent));
            }
            break;
        }
        best = Some(m);
        tokio::time::sleep(Duration::from_millis(55)).await;
    }
    best.ok_or_else(|| {
        "Нет ответа на тест. Проверьте версию хоста и завершите активный сеанс.".into()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn estimate_has_headroom_and_accounts_for_delayed_delivery() {
        let n = packets(8).unwrap();
        let fast = evaluate(n, n, Duration::from_millis(350));
        let slow = evaluate(n, n / 2, Duration::from_millis(720));
        assert_eq!(fast.recommended_mbps, 79);
        assert!(slow.mbps < 26. && slow.loss_percent >= 50.);
        assert!(packets(9).is_none());
        let first = packets(0).unwrap();
        assert!(!evaluate(first, first - 1, Duration::from_millis(MS)).sustainable(1));
        assert!(!evaluate(first, first, Duration::from_millis(500)).sustainable(1));
        assert!(evaluate(first, first, Duration::from_millis(MS)).sustainable(1));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn send_step_retries_transient_nobufs_and_delivers_all_packets() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let expected = packets(0).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let delivered = Arc::new(Mutex::new(Vec::new()));

        send_step_with(0, |payload| {
            let call = calls.fetch_add(1, Ordering::Relaxed);
            let delivered = Arc::clone(&delivered);
            async move {
                if call == 3 || call == 17 {
                    return Err(io::Error::from_raw_os_error(10055));
                }
                delivered
                    .lock()
                    .unwrap()
                    .push(u16::from_be_bytes([payload[5], payload[6]]));
                Ok(payload.len())
            }
        })
        .await
        .unwrap();

        let seqs = delivered.lock().unwrap();
        assert_eq!(seqs.len(), expected);
        assert_eq!(*seqs, (0..expected as u16).collect::<Vec<_>>());
        assert_eq!(calls.load(Ordering::Relaxed), expected + 2);
    }

    #[tokio::test]
    async fn send_step_aborts_on_permanent_error_and_rejects_invalid_step() {
        assert_eq!(
            send_step_with(9, |_| async { Ok(LEN) })
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        let mut calls = 0usize;
        let err = send_step_with(0, |_| {
            calls += 1;
            async { Err(io::Error::from(io::ErrorKind::PermissionDenied)) }
        })
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn send_step_stops_cleanly_on_persistent_nobufs() {
        let mut calls = 0usize;
        send_step_with(0, |_| {
            calls += 1;
            async { Err(io::Error::from_raw_os_error(10055)) }
        })
        .await
        .unwrap();
        assert_eq!(calls, MAX_TRANSIENT_RETRIES);
    }
}
