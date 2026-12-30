use super::validate_reply;
use core_protocol::{ClientHello, ControlMessage, ServerHello, StreamSize};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(test)]
use tokio::net::UdpSocket;
use tokio::sync::{oneshot, Notify};
use tokio::time::{timeout, timeout_at, Instant};

pub trait Channel: Sync {
    fn send_to(
        &self,
        data: &[u8],
        peer: SocketAddr,
    ) -> impl std::future::Future<Output = std::io::Result<usize>> + Send;
    fn recv_from(
        &self,
        data: &mut [u8],
    ) -> impl std::future::Future<Output = std::io::Result<(usize, SocketAddr)>> + Send;
}
macro_rules! channel {
    ($t:ty) => {
        impl Channel for $t {
            async fn send_to(&self, data: &[u8], peer: SocketAddr) -> std::io::Result<usize> {
                self.send_to(data, peer).await
            }
            async fn recv_from(&self, data: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
                self.recv_from(data).await
            }
        }
    };
}
channel!(core_transport::secure::Control);
#[cfg(test)]
channel!(UdpSocket);
pub struct Handshake<'a, S: Channel> {
    pub socket: &'a S,
    pub host: SocketAddr,
    pub running: &'a AtomicBool,
    pub cancel: &'a Notify,
    pub rate: u32,
    pub size: StreamSize,
}

impl<S: Channel> Handshake<'_, S> {
    pub async fn release(&self, session_id: u64, reason: &str) {
        if let Ok(bytes) = (ControlMessage::Disconnect {
            session_id,
            reason: reason.into(),
        })
        .to_packet()
        {
            let _ = self.socket.send_to(&bytes, self.host).await;
        }
    }

    async fn exchange(
        &self,
        request: &ControlMessage,
        retired: Option<u64>,
    ) -> Result<ServerHello, String> {
        let bytes = request.to_packet().map_err(|e| e.to_string())?;
        let mut buf = [0u8; core_protocol::MAX_CONTROL_PACKET_SIZE as usize + 1];
        for wait_ms in core_protocol::HELLO_RESPONSE_WAITS_MS {
            if !self.running.load(Ordering::Acquire) {
                return Err("Подключение отменено".into());
            }
            self.socket
                .send_to(&bytes, self.host)
                .await
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            while Instant::now() < deadline {
                let cancelled = self.cancel.notified();
                if !self.running.load(Ordering::Acquire) {
                    return Err("Подключение отменено".into());
                }
                let packet = tokio::select! {
                    _=cancelled=>return Err("Подключение отменено".into()),
                    packet=timeout_at(deadline,self.socket.recv_from(&mut buf))=>packet,
                };
                let (len, src) = match packet {
                    Ok(Ok(received)) => received,
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "transient handshake socket error");
                        tokio::select! {
                            _ = self.cancel.notified() => return Err("Подключение отменено".into()),
                            _ = timeout_at(deadline, tokio::time::sleep(Duration::from_millis(25))) => {}
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                if src != self.host {
                    continue;
                }
                let msg = match ControlMessage::from_packet(&buf[..len]) {
                    Ok(msg) if msg.validate().is_ok() => msg,
                    _ => continue,
                };
                match msg {
                    ControlMessage::ServerHello(h)
                        if h.session_id != 0 && Some(h.session_id) != retired =>
                    {
                        return Ok(h)
                    }
                    ControlMessage::Disconnect {
                        session_id: 0,
                        reason,
                    } if reason == "incompatible_protocol" => {
                        return Err("Несовместимая версия протокола. Обновите оба ПК до v3.".into())
                    }
                    ControlMessage::Disconnect {
                        session_id: 0,
                        reason,
                    } if reason == "no_common_codec" => {
                        return Err(if self.size != StreamSize::Native {
                            "Хост не смог подготовить видеопоток в выбранном разрешении. Сверьте диагностику хоста; можно сравнить с исходным разрешением."
                        } else {
                            "На хосте не удалось открыть кодировщик для предложенных клиентом форматов. Проверьте диагностику хоста."
                        }
                        .into())
                    }
                    _ => {}
                }
            }
        }
        Err(match request {
            ControlMessage::ClientHelloWithSize{..}=>"Хост не ответил. Проверьте подключение и обновите хост для изменения разрешения.",
            ControlMessage::ClientHelloWithRate{..}=>"Хост не ответил. Проверьте подключение и версию хоста. Для выбранных FPS или битрейта нужен обновлённый хост.",
            _=>"Хост не ответил на рукопожатие (таймаут ServerHello). Проверьте IP/Tailscale, фаервол (UDP 48001) и совпадение Auth Token.",
        }.into())
    }

    // One control reader owns the socket until a decoder is ready. Each retry
    // removes the rejected codec and requires a fresh session on the same ports.
    pub async fn negotiate<T>(
        &self,
        mut offer: ClientHello,
        mut prepare: impl FnMut(&ServerHello) -> Result<(T, oneshot::Receiver<bool>), String>,
    ) -> Result<(ServerHello, T), String> {
        let mut retired = None;
        while let Some(&first) = offer.supported_codecs.first() {
            offer.preferred_codec = Some(first);
            let request = ControlMessage::stream_request(offer.clone(), self.rate, self.size);
            let reply = self.exchange(&request, retired).await?;
            let sid = reply.session_id;
            let dimensions = (reply.width, reply.height);
            let valid =
                validate_reply(&reply, &offer.supported_codecs, offer.target_fps).and_then(|_| {
                    if self.size.fit(dimensions) != dimensions {
                        Err("Хост превысил выбранное разрешение видео".into())
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = valid {
                self.release(sid, "invalid_stream").await;
                return Err(error);
            }
            let cancelled = self.cancel.notified();
            if !self.running.load(Ordering::Acquire) {
                self.release(sid, "cancelled").await;
                return Err("Подключение отменено".into());
            }
            let (worker, ready) = match prepare(&reply) {
                Ok(result) => result,
                Err(error) => {
                    self.release(sid, "decoder_start_failed").await;
                    return Err(error);
                }
            };
            let result = tokio::select! {
                _=cancelled=>None,
                result=timeout(Duration::from_secs(5),ready)=>Some(result),
            };
            if result.is_none() || !self.running.load(Ordering::Acquire) {
                self.release(sid, "cancelled").await;
                return Err("Подключение отменено".into());
            }
            match result {
                Some(Ok(Ok(true))) => {
                    if matches!(request, ControlMessage::ClientHello(_)) {
                        let settings = ControlMessage::ChangeStreamSettings {
                            session_id: sid,
                            target_bitrate_kbps: self.rate,
                            target_fps: reply.target_fps,
                        };
                        if let Ok(bytes) = settings.to_packet() {
                            let _ = self.socket.send_to(&bytes, self.host).await;
                        }
                    }
                    return Ok((reply, worker));
                }
                Some(Ok(Ok(false))) | Some(Err(_)) | Some(Ok(Err(_))) => {
                    let timed_out = matches!(result, Some(Err(_)));
                    drop(worker);
                    self.release(
                        sid,
                        if timed_out {
                            "decoder_unavailable"
                        } else {
                            "decoder_init_failed"
                        },
                    )
                    .await;
                    retired = Some(sid);
                    offer
                        .supported_codecs
                        .retain(|c| *c != reply.selected_codec);
                    tracing::warn!(
                        codec = ?reply.selected_codec,
                        ?dimensions,
                        timed_out,
                        remaining = ?offer.supported_codecs,
                        "decoder rejected or failed to start for negotiated format"
                    );
                    if offer.supported_codecs.is_empty() {
                        return Err(if timed_out {
                            "Декодер не ответил при запуске".into()
                        } else {
                            format!(
                                "Не удалось открыть декодер {:?} для {}×{}",
                                reply.selected_codec, reply.width, reply.height
                            )
                        });
                    }
                }
                None => {
                    self.release(sid, "cancelled").await;
                    return Err("Подключение отменено".into());
                }
            }
        }
        Err("Нет доступных видеодекодеров Media Foundation".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::VideoCodec::{self, H264, HEVC};

    async fn pair() -> (UdpSocket, UdpSocket) {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        host.connect(client.local_addr().unwrap()).await.unwrap();
        (client, host)
    }

    async fn receive(host: &UdpSocket) -> ControlMessage {
        let mut bytes = [0; 2048];
        let n = timeout(Duration::from_secs(2), host.recv(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        ControlMessage::from_packet(&bytes[..n]).unwrap()
    }

    async fn reply(host: &UdpSocket, sid: u64, codec: VideoCodec) {
        let response = ControlMessage::ServerHello(ServerHello {
            session_id: sid,
            selected_codec: codec,
            width: 960,
            height: 540,
            ..Default::default()
        });
        host.send(&response.to_packet().unwrap()).await.unwrap();
    }

    fn offer() -> ClientHello {
        ClientHello {
            supported_codecs: vec![HEVC, H264],
            ..Default::default()
        }
    }

    fn ready(ok: bool) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        tx.send(ok).unwrap();
        rx
    }

    #[tokio::test]
    async fn lost_initial_offer_retries_before_one_second() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::P540,
        };
        let server = async {
            let first = receive(&host).await.to_packet().unwrap();
            let start = Instant::now();
            let second = receive(&host).await.to_packet().unwrap();
            assert!(start.elapsed() < Duration::from_millis(900));
            assert_eq!(first, second);
            reply(&host, 19, H264).await;
        };
        let (result, ()) = tokio::join!(
            handshake.negotiate(offer(), |_| Ok(((), ready(true)))),
            server
        );
        assert_eq!(result.unwrap().0.session_id, 19);
    }

    #[tokio::test]
    async fn retry_preserves_limits_and_ignores_retired_reply() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::P540,
        };
        let server = async {
            for (sid, codec, expected) in [(11, HEVC, vec![HEVC, H264]), (12, H264, vec![H264])] {
                let ControlMessage::ClientHelloWithSize {
                    hello,
                    video_kbps,
                    size,
                } = receive(&host).await
                else {
                    panic!("expected size offer")
                };
                assert_eq!(hello.supported_codecs, expected);
                assert_eq!(hello.preferred_codec, Some(codec));
                assert_eq!(hello.video_port, offer().video_port);
                assert_eq!((size, video_kbps), (StreamSize::P540, 2000));
                if sid == 12 {
                    reply(&host, 11, HEVC).await;
                }
                reply(&host, sid, codec).await;
                if sid == 11 {
                    assert!(matches!(
                        receive(&host).await,
                        ControlMessage::Disconnect { session_id: 11, .. }
                    ));
                }
            }
        };
        let mut attempts = Vec::new();
        let connect = handshake.negotiate(offer(), |h| {
            attempts.push(h.selected_codec);
            Ok((h.session_id, ready(h.selected_codec == H264)))
        });
        let (result, ()) = tokio::join!(connect, server);
        let (h, worker) = result.unwrap();
        assert_eq!((h.session_id, worker), (12, 12));
        assert_eq!(attempts, [HEVC, H264]);
    }

    #[tokio::test]
    async fn rejection_is_bounded_even_if_host_chooses_second_codec() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::Native,
        };
        let server = async {
            for (sid, codec) in [(11, H264), (12, HEVC)] {
                let ControlMessage::ClientHelloWithRate {
                    hello,
                    video_kbps: 2000,
                } = receive(&host).await
                else {
                    panic!("expected rate offer")
                };
                assert!(hello.supported_codecs.contains(&codec));
                if sid == 12 {
                    assert_eq!(hello.supported_codecs, [HEVC]);
                }
                reply(&host, sid, codec).await;
                assert!(
                    matches!(receive(&host).await,ControlMessage::Disconnect{session_id,..} if session_id==sid)
                );
            }
        };
        let connect = handshake.negotiate(offer(), |_| Ok(((), ready(false))));
        let (result, ()) = tokio::join!(connect, server);
        assert!(result.unwrap_err().contains("HEVC"));
    }

    #[tokio::test]
    async fn legacy_settings_only_follow_decoder_readiness() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 25000,
            size: StreamSize::Native,
        };
        let server = async {
            assert!(matches!(
                receive(&host).await,
                ControlMessage::ClientHello(_)
            ));
            reply(&host, 15, H264).await;
            assert!(matches!(
                receive(&host).await,
                ControlMessage::ChangeStreamSettings {
                    session_id: 15,
                    target_bitrate_kbps: 25000,
                    target_fps: 60
                }
            ));
        };
        let (result, ()) = tokio::join!(
            handshake.negotiate(offer(), |_| Ok(((), ready(true)))),
            server
        );
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn decoder_startup_timeout_falls_back_to_next_codec() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::P540,
        };
        let server = async {
            let _ = receive(&host).await;
            reply(&host, 31, HEVC).await;
            assert!(matches!(
                receive(&host).await,
                ControlMessage::Disconnect { session_id: 31, .. }
            ));
            let _ = receive(&host).await;
            reply(&host, 32, H264).await;
        };
        let mut attempts = Vec::new();
        let connect = handshake.negotiate(offer(), |h| {
            attempts.push(h.selected_codec);
            if h.selected_codec == HEVC {
                let (_tx, rx) = oneshot::channel();
                Ok((h.session_id, rx))
            } else {
                Ok((h.session_id, ready(true)))
            }
        });
        let (result, ()) = tokio::join!(connect, server);
        let (h, worker) = result.unwrap();
        assert_eq!((h.session_id, worker), (32, 32));
        assert_eq!(attempts, [HEVC, H264]);
    }

    #[tokio::test]
    async fn exchange_ignores_invalid_server_hello_with_zero_port() {
        let (client, host) = pair().await;
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::P540,
        };
        let server = async {
            let _ = receive(&host).await;
            let invalid = ControlMessage::ServerHello(ServerHello {
                session_id: 41,
                selected_codec: H264,
                video_port: 0,
                width: 960,
                height: 540,
                ..Default::default()
            });
            host.send(&invalid.to_packet().unwrap()).await.unwrap();
            reply(&host, 42, H264).await;
        };
        let (result, ()) = tokio::join!(
            handshake.negotiate(offer(), |_| Ok(((), ready(true)))),
            server
        );
        assert_eq!(result.unwrap().0.session_id, 42);
    }

    #[tokio::test]
    #[ignore = "requires Windows H.264 media components"]
    async fn real_avc_worker_after_rejected_hevc() {
        use crate::app::{start_decoder, StreamFrameData};
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let (client, host) = pair().await;
        let running = Arc::new(AtomicBool::new(true));
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &running,
            cancel: &Notify::new(),
            rate: 2000,
            size: StreamSize::Native,
        };
        let server = async {
            let _ = receive(&host).await;
            reply(&host, 10, HEVC).await;
            assert!(matches!(
                receive(&host).await,
                ControlMessage::Disconnect { session_id: 10, .. }
            ));
            let _ = receive(&host).await;
            let response = ControlMessage::ServerHello(ServerHello {
                session_id: 11,
                width: 320,
                height: 240,
                ..Default::default()
            });
            host.send(&response.to_packet().unwrap()).await.unwrap();
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let connect = handshake.negotiate(offer(), |h| {
            if h.selected_codec == HEVC {
                return Ok((None, ready(false)));
            }
            let (worker, ready) =
                start_decoder(h, None, Arc::default(), running.clone(), tx.clone())?;
            Ok((Some(worker), ready))
        });
        let (result, ()) = tokio::join!(connect, server);
        let (h, worker) = result.unwrap();
        let worker = worker.unwrap();
        let bytes = include_bytes!("../fixtures/levels.h264");
        let mut start = 0;
        let mut levels = Vec::new();
        // Feed at the fixture cadence. A burst spanning two GOPs can evict
        // earlier outputs while the consumer is still reading the first pair.
        for (i, end) in bytes
            .windows(5)
            .enumerate()
            .filter_map(|(i, b)| (i > 0 && b == [0, 0, 0, 1, 9]).then_some(i))
            .chain(std::iter::once(bytes.len()))
            .enumerate()
        {
            let frame = core_transport::ReassembledFrame {
                session_id: h.session_id,
                frame_id: i as u32,
                timestamp_us: i as u64 * 16667,
                is_keyframe: i % 4 == 0,
                repaired: false,
                data: bytes[start..end].to_vec(),
            };
            assert!(!worker.raw_frame_queue.push(super::super::DecoderInput {
                recycle: None,
                frame,
                recovery_epoch: 0
            }));
            start = end;
            let wait = if end == bytes.len() {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(40)
            };
            let Ok(frame) = timeout(wait, async {
                loop {
                    if let Some(frame) = worker.frame_queue.inner.lock().pop_front() {
                        break frame;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            else {
                continue;
            };
            assert_eq!((frame.width, frame.height), (320, 240));
            let StreamFrameData::Cpu { data } = frame.payload else {
                panic!("expected CPU delivery")
            };
            levels.push(data[0]);
            if levels.len() == 2 {
                break;
            }
        }
        worker.raw_frame_queue.close();
        assert!(
            levels.len() == 2 && levels[0].abs_diff(levels[1]) > 170,
            "luma samples {levels:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_releases_pending_session_without_retry() {
        let (client, host) = pair().await;
        let cancel = Notify::new();
        let handshake = Handshake {
            socket: &client,
            host: host.local_addr().unwrap(),
            running: &AtomicBool::new(true),
            cancel: &cancel,
            rate: 25000,
            size: StreamSize::Native,
        };
        let server = async {
            assert!(matches!(
                receive(&host).await,
                ControlMessage::ClientHello(_)
            ));
            reply(&host, 16, H264).await;
            assert!(matches!(
                receive(&host).await,
                ControlMessage::Disconnect { session_id: 16, .. }
            ));
        };
        let connect = handshake.negotiate(offer(), |_| {
            cancel.notify_waiters();
            Ok(oneshot::channel::<bool>())
        });
        let (result, ()) = tokio::join!(connect, server);
        assert!(result.unwrap_err().contains("отменено"));
    }
}
