//! Opt-in desktop capture on IPv4 loopback. Never sends input or clipboard data.
use client_app::app::handshake::Handshake;
use core_protocol::{ClientHello, ControlMessage, StreamSize};
use core_transport::{
    secure::{Control, Media},
    FrameReassembler, ReassembledFrame,
};
use host_server::{HostConfig, RemoteWardHost};
use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, Notify},
    time::{sleep, timeout},
};

async fn await_reply(
    ctrl: &Control,
    expected: impl Fn(&ControlMessage) -> bool,
    missing: &str,
) -> Result<ControlMessage, String> {
    timeout(Duration::from_secs(4), async {
        let mut buf = [0; 2048];
        loop {
            let (n, _) = ctrl.recv_from(&mut buf).await.map_err(|e| e.to_string())?;
            let msg = ControlMessage::from_packet(&buf[..n]).map_err(|e| e.to_string())?;
            if expected(&msg) {
                return Ok(msg);
            }
        }
    })
    .await
    .map_err(|_| missing.to_owned())?
}

async fn next_keyframe(
    media: &Media,
    video_addr: SocketAddr,
    reassembler: &mut FrameReassembler,
    until: Instant,
) -> Result<Option<ReassembledFrame>, String> {
    let mut buf = [0; 2048];
    while Instant::now() < until {
        match media.recv_from(&mut buf) {
            Ok((n, src)) if src == video_addr => {
                if let Ok(Some(frame)) = reassembler.process_packet(&buf[..n]) {
                    if frame.is_keyframe {
                        return Ok(Some(frame));
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                sleep(Duration::from_millis(1)).await;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(None)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "uses the active Windows desktop, D3D11 and a real H.264 encoder"]
async fn real_host_handshake_video_refresh_and_shutdown() {
    host_server::init_dpi();
    let ip = Ipv4Addr::LOCALHOST;
    let c = UdpSocket::bind((ip, 0)).unwrap();
    let v = UdpSocket::bind((ip, 0)).unwrap();
    let addr = c.local_addr().unwrap();
    let video_addr = v.local_addr().unwrap();
    let config = HostConfig {
        auth_token: HostConfig::new_auth_token(),
        control_port: addr.port(),
        video_port: video_addr.port(),
        bind_ip: ip.into(),
        stun: false,
        lan_discovery: false,
        clipboard: false,
        ..Default::default()
    };
    let token = config.auth_token;
    let host = Arc::new(RemoteWardHost::new(config));
    let state = host.state();
    drop((c, v));
    let server = host.clone();
    let task = tokio::spawn(async move { server.run().await.map_err(|e| e.to_string()) });
    let result = timeout(Duration::from_secs(60), async {
        while !state.capture_primed.load(Ordering::Acquire) {
            if task.is_finished() {
                return Err("host stopped before capture".to_owned());
            }
            sleep(Duration::from_millis(25)).await;
        }
        let measured = core_transport::bandwidth::measure(&addr.to_string(), token).await?;
        eprintln!(
            "loopback {:.1} Mbps, {:.1}% loss",
            measured.mbps, measured.loss_percent
        );
        if measured.mbps <= 0. || state.session_id.load(Ordering::Acquire) != 0 {
            return Err("probe created a session".into());
        }
        let mut previous_session = None;
        for attempt in 0..2 {
            if attempt == 1 {
                // Close both sockets without Disconnect, as on a network change.
                sleep(Duration::from_millis(2500)).await;
                if Some(state.session_id.load(Ordering::Acquire)) != previous_session {
                    return Err("host retired a recoverable session too early".into());
                }
                let expiry = Duration::from_millis(core_protocol::HOST_SESSION_EXPIRE_MS);
                timeout(expiry, async {
                    while state.session_id.load(Ordering::Acquire) != 0 {
                        sleep(Duration::from_millis(50)).await;
                    }
                }).await.map_err(|_| "host did not retire the abandoned session")?;
            }
            let raw = tokio::net::UdpSocket::bind((ip, 0)).await.unwrap();
            let ctrl = Control::connect(Arc::new(raw), addr, token)
                .await
                .map_err(|e| e.to_string())?;
            let media = UdpSocket::bind((ip, 0)).unwrap();
            core_transport::optimize_std_udp_socket(&media);
            socket2::SockRef::from(&media).set_recv_buffer_size(8 * 1024 * 1024).unwrap();
            let port = media.local_addr().unwrap().port();
            media.set_nonblocking(true).unwrap();
            let media = ctrl.media(media);
            let handshake = Handshake {
                socket: &ctrl,
                host: addr,
                running: &AtomicBool::new(true),
                cancel: &Notify::new(),
                rate: 2500,
                size: if attempt == 0 {
                    StreamSize::P720
                } else {
                    StreamSize::P540
                },
            };
            let offer = ClientHello {
                client_token: token,
                video_port: port,
                target_fps: 30,
                ..Default::default()
            };
            let (reply, mut decoder) = handshake
                .negotiate(offer, |reply| {
                    let mut decoder = client_app::MftVideoDecoder::new(
                        reply.width,
                        reply.height,
                        reply.selected_codec,
                    )
                    .map_err(|e| e.to_string())?;
                    decoder.set_fps(reply.target_fps);
                    let (tx, rx) = oneshot::channel();
                    tx.send(true).unwrap();
                    Ok((decoder, rx))
                })
                .await?;
            let sid = reply.session_id;
            if reply.video_port != video_addr.port() || previous_session == Some(sid) {
                return Err("wrong media port or stale session after reconnect".into());
            }
            previous_session = Some(sid);
            ctrl.activate(addr, sid);
            let negotiated = std::net::SocketAddr::new(addr.ip(), reply.video_port);
            media
                .send_to(
                    core_protocol::DatagramHeader::new_hole_punch(sid).as_bytes(),
                    negotiated,
                )
                .unwrap();
            if state.session_id.load(Ordering::Acquire) != sid || reply.target_fps != 30 {
                return Err("session mismatch".into());
            }
            let ping = ControlMessage::Ping {
                session_id: sid,
                sequence: 1,
                send_timestamp_us: 0,
            };
            ctrl.send_to(&ping.to_packet().unwrap(), addr).await.unwrap();
            ctrl.send_to(
                &ControlMessage::SetHostAudioEnabled {
                    session_id: sid,
                    enabled: false,
                }
                .to_packet()
                .unwrap(),
                addr,
            )
            .await
            .unwrap();
            let mut r = FrameReassembler::new(Duration::from_millis(100));
            r.set_expected_session_id(Some(sid));
            let ack = await_reply(
                &ctrl,
                |msg| matches!(msg, ControlMessage::HostAudioAck { session_id, .. } if *session_id == sid),
                "missing host audio acknowledgement",
            ).await?;
            if !matches!(ack, ControlMessage::HostAudioAck { enabled: false, .. }) {
                return Err("invalid host audio acknowledgement".into());
            }
            let mut ids = Vec::new();
            let mut decoded = false;
            let mut discard_first = attempt == 0;
            for _ in 0..2 {
                let req = ControlMessage::RequestKeyframe {
                    session_id: sid,
                    reason: core_protocol::KeyframeReason::UserRequest,
                };
                let until = Instant::now() + Duration::from_secs(3);
                while Instant::now() < until {
                    ctrl.send_to(&req.to_packet().unwrap(), addr).await.unwrap();
                    let retry = until.min(Instant::now() + Duration::from_millis(350));
                    let Some(frame) = next_keyframe(&media, video_addr, &mut r, retry).await? else {
                        continue;
                    };
                    if std::mem::take(&mut discard_first) {
                        continue;
                    }
                    if frame.data.windows(4).any(|p| p[..3] == [0, 0, 1] && p[3] & 31 == 5) {
                        if let Some(image) = decoder.decode(&frame.data).map_err(|e| e.to_string())? {
                            decoded |= (image.width, image.height) == (reply.width, reply.height)
                                && !image.data.is_empty();
                        }
                        ids.push(frame.frame_id);
                        break;
                    }
                }
            }
            if attempt == 0 {
                for (sequence, limit) in [(1, StreamSize::P540), (2, StreamSize::P720)] {
                    if sequence == 2 {
                        sleep(Duration::from_millis(3100)).await;
                    }
                    let requested = Instant::now();
                    let request = ControlMessage::StreamProbe {
                        session_id: sid,
                        sequence,
                        limit: Some(limit),
                    };
                    ctrl.send_to(&ping.to_packet().unwrap(), addr).await.unwrap();
                    ctrl.send_to(&request.to_packet().unwrap(), addr)
                        .await
                        .unwrap();
                    let expected = limit.fit((
                        state.display_width.load(Ordering::Relaxed),
                        state.display_height.load(Ordering::Relaxed),
                    ));
                    let report = await_reply(
                        &ctrl,
                        |msg| matches!(msg,
                            ControlMessage::StreamReport { session_id, sequence: ack, .. }
                            if *session_id == sid && *ack == sequence
                        ),
                        "missing stream report",
                    ).await?;
                    if !matches!(report, ControlMessage::StreamReport {
                        width, height, encode_us, ..
                    } if (width, height) == expected && encode_us > 0) {
                        return Err(format!("invalid resize report, expected {expected:?}"));
                    }
                    decoder.flush();
                    let start = Instant::now();
                    let mut resized = false;
                    let mut requests = 0;
                    let mut keyframes = 0;
                    let mut keyframe_bytes = 0;
                    while start.elapsed() < Duration::from_secs(4) {
                        requests += 1;
                        let req = ControlMessage::RequestKeyframe {
                            session_id: sid,
                            reason: core_protocol::KeyframeReason::DecoderReset,
                        };
                        ctrl.send_to(&req.to_packet().unwrap(), addr).await.unwrap();
                        let until = Instant::now() + Duration::from_millis(300);
                        while let Some(frame) = next_keyframe(&media, video_addr, &mut r, until).await? {
                            keyframes += 1;
                            keyframe_bytes += frame.data.len();
                            if let Some(image) = decoder.decode(&frame.data).map_err(|e| e.to_string())? {
                                resized = (image.width, image.height) == expected && !image.data.is_empty();
                                if resized {
                                    break;
                                }
                            }
                        }
                        if resized {
                            break;
                        }
                    }
                    if !resized {
                        return Err(format!("no decoded frame after resize {expected:?}"));
                    }
                    let decoded = Instant::now();
                    let until = decoded + Duration::from_millis(300);
                    while let Some(frame) = next_keyframe(&media, video_addr, &mut r, until).await? {
                        keyframes += 1;
                        keyframe_bytes += frame.data.len();
                    }
                    eprintln!("live resize {expected:?} ack_ms={} decoded_ms={} requests={requests} keyframes={keyframes} keyframe_bytes={keyframe_bytes}",
                        start.duration_since(requested).as_millis(), decoded.duration_since(requested).as_millis());
                }
            }
            if attempt == 1 {
                handshake.release(sid, "loopback_complete").await;
            }
            if ids.len() != 2 || ids[0] == ids[1] {
                return Err(format!("expected two IDRs, got {ids:?}"));
            }
            if !decoded {
                return Err("no decoded H.264 image".into());
            }
        }
        Ok(())
    })
    .await;
    host.stop();
    timeout(Duration::from_secs(10), task)
        .await
        .expect("host teardown")
        .unwrap()
        .unwrap();
    result.expect("session timeout").unwrap();
    assert_eq!(state.session_id.load(Ordering::Acquire), 0);
}
