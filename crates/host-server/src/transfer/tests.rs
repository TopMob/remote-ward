use super::*;
use std::fs;
use tokio::net::UdpSocket;

#[test]
fn budget_respects_primary_traffic_and_stops_on_congestion() {
    let now = Instant::now();
    let mut b = Budget {
        since: now,
        total: 0,
        sent: 0,
        rate: 0,
        credit: 0,
        at: now,
    };
    assert_eq!(
        b.allowance(now + Duration::from_secs(1), 375000, 3000, false),
        0
    );
    assert_eq!(
        b.allowance(now + Duration::from_secs(2), 375000, 3000, false),
        4
    );
    assert_eq!(b.rate, 1436);
    assert_eq!(
        b.allowance(now + Duration::from_secs(3), 375000, 3000, true),
        0
    );
}

#[test]
fn duplicate_offer_refusal_timeout_and_lost_done_are_idempotent() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = tempfile::tempdir()?;
    let file = src.path().join("empty");
    fs::write(&file, [])?;
    let mut source = storage::Source::new(file, || true)?;
    let offer = Packet::Offer(source.offer.clone());
    let now = Instant::now();
    let mut e = engine::Engine::new(true, now);
    let output = std::cell::RefCell::new(Vec::new());
    let send = |id, p| output.borrow_mut().push((id, p));
    e.packet(1, offer.clone(), now, &|| true, &send)?;
    e.stop(Phase::Refused, &send);
    e.packet(1, offer.clone(), now, &|| true, &send)?;
    assert!(matches!(output.borrow().last(), Some((1, Packet::Refuse))));
    e.packet(3, offer.clone(), now, &|| true, &send)?;
    e.command(Command::Accept(1, tmp.path().into()), now, &|| true, &send)?;
    assert_eq!(e.view.phase, Phase::Waiting);
    e.command(Command::Accept(3, tmp.path().into()), now, &|| true, &send)?;
    e.packet(3, offer.clone(), now, &|| true, &send)?;
    assert!(matches!(output.borrow().last(), Some((3, Packet::Accept))));
    e.packet(
        3,
        Packet::Chunk {
            index: 0,
            block: source.read()?,
        },
        now,
        &|| true,
        &send,
    )?;
    let end = Packet::Chunk {
        index: 1,
        block: source.read()?,
    };
    for _ in 0..2 {
        e.packet(3, end.clone(), now, &|| true, &send)?;
        assert!(matches!(output.borrow().last(), Some((3, Packet::Done))));
    }
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    e.packet(5, offer.clone(), now, &|| true, &send)?;
    e.packet(7, offer.clone(), now, &|| true, &send)?;
    e.tick(now + Duration::from_secs(121), 4, &send)?;
    assert_eq!(e.view.phase, Phase::Timeout);
    e.packet(7, offer.clone(), now, &|| true, &send)?;
    assert!(matches!(output.borrow().last(), Some((7, Packet::Refuse))));
    e.packet(9, Packet::Cancel, now, &|| true, &send)?;
    e.packet(9, offer, now, &|| true, &send)?;
    assert_eq!(e.view.phase, Phase::Timeout);
    Ok(())
}

async fn pump(
    socket: Arc<Control>,
    addr: SocketAddr,
    peer: Endpoint,
    host: bool,
    echoes: Arc<AtomicU64>,
) {
    let mut buf = [0; 2048];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await.unwrap();
        assert_eq!(from, addr);
        let msg = ControlMessage::from_packet(&buf[..n]).unwrap();
        assert_eq!(msg.session_id(), Some(77));
        match msg {
            ControlMessage::Ping {
                sequence,
                send_timestamp_us,
                ..
            } => {
                let pong = ControlMessage::Pong {
                    session_id: 77,
                    sequence,
                    send_timestamp_us,
                }
                .to_packet()
                .unwrap();
                socket.send_session(77, &pong, addr).await.unwrap();
            }
            ControlMessage::Pong { .. } => {
                echoes.fetch_add(1, Ordering::Relaxed);
            }
            ControlMessage::Capabilities {
                bits, reply: false, ..
            } if host => {
                let bytes = ControlMessage::Capabilities {
                    session_id: 77,
                    bits: negotiate(true, bits),
                    reply: true,
                }
                .to_packet()
                .unwrap();
                socket.send_session(77, &bytes, addr).await.unwrap();
            }
            ControlMessage::Capabilities {
                bits, reply: true, ..
            } if !host => peer.negotiate(bits),
            ControlMessage::Transfer {
                session_id,
                id,
                packet,
            } => peer.receive(session_id, id, packet),
            _ => panic!("unexpected message"),
        }
    }
}

async fn wait(handle: &Handle, phase: Phase) -> View {
    let start = Instant::now();
    loop {
        let v = handle.view();
        if v.phase == phase {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "wanted {phase:?}, saw {:?} {} {}",
            v.phase,
            v.done,
            v.total
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn exercise(host: bool, socket: Arc<Control>, addr: SocketAddr) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    socket.activate(addr, 77);
    socket.set_outbound_rate(10000);
    let endpoint = Endpoint::start(socket.clone(), addr, 77, host, || true, || (10000, false))?;
    let ui = endpoint.handle.clone();
    endpoint.receive(
        76,
        11,
        Packet::Offer(Offer {
            name: "wrong".into(),
            directory: false,
            bytes: 0,
            entries: 1,
        }),
    );
    let echoes = Arc::new(AtomicU64::default());
    let pump = tokio::spawn(pump(socket.clone(), addr, endpoint, host, echoes.clone()));
    let traffic = tokio::spawn(async move {
        let drain = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let media = socket.media(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let target = drain.local_addr().unwrap();
        drain.set_nonblocking(true).unwrap();
        let mut frame = 0u32;
        let mut ticks = tokio::time::interval(Duration::from_millis(16));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            frame += 1;
            for (channel, size) in [
                (core_protocol::ChannelId::Video, 1100),
                (core_protocol::ChannelId::AudioHostToClient, 160),
            ] {
                let header =
                    core_protocol::DatagramHeader::new(77, channel, 0, frame, 0, 1, 0, size);
                let mut packet = header.as_bytes().to_vec();
                packet.resize(packet.len() + size as usize, 0);
                media.send_to(&packet, target).unwrap();
            }
            while drain.recv(&mut [0; 1500]).is_ok() {}
            let ping = ControlMessage::Ping {
                session_id: 77,
                sequence: frame,
                send_timestamp_us: 0,
            }
            .to_packet()
            .unwrap();
            socket.send_session(77, &ping, addr).await.unwrap();
        }
    });
    let payload: Vec<u8> = (0..524291).map(|i| (i % 251) as u8).collect();
    let path = tmp.path().join("Данные");
    if host {
        let v = wait(&ui, Phase::Waiting).await;
        assert_eq!(v.id, 1);
        assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
        ui.accept(v.id, tmp.path().into());
        wait(&ui, Phase::Complete).await;
        assert_eq!(fs::read(path.join("file"))?, payload);
        assert!(path.join("empty").is_dir());
        ui.send(path.join("file"));
        let v = wait(&ui, Phase::Waiting).await;
        assert_eq!(v.id, 3);
        ui.accept(v.id, tmp.path().into());
        wait(&ui, Phase::Receiving).await;
        ui.cancel(v.id);
        wait(&ui, Phase::Cancelled).await;
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    } else {
        wait(&ui, Phase::Ready).await;
        fs::create_dir_all(path.join("empty"))?;
        fs::write(path.join("file"), &payload)?;
        ui.send(path.clone());
        let v = wait(&ui, Phase::Waiting).await;
        assert_eq!(v.id, 2);
        ui.accept(v.id, tmp.path().into());
        wait(&ui, Phase::Complete).await;
        assert_eq!(fs::read(tmp.path().join("file"))?, payload);
        let more = tmp.path().join("cancel");
        fs::write(&more, payload)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        ui.send(more);
        wait(&ui, Phase::Cancelled).await;
    }
    traffic.abort();
    assert!(traffic.await.unwrap_err().is_cancelled());
    let responses = echoes.load(Ordering::Relaxed);
    println!("host={host} concurrent control echoes={responses}");
    assert!(responses > 10);
    pump.abort();
    let _ = pump.await;
    wait(&ui, Phase::Disconnected).await;
    Ok(())
}

#[tokio::test]
async fn disconnect_cleans_partial_and_new_session_ignores_old_offer() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let raw = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let addr = raw.local_addr()?;
    let socket = Arc::new(Control::server(raw));
    let offer = Packet::Offer(Offer {
        name: "incomplete".into(),
        directory: false,
        entries: 1,
        bytes: 2048,
    });
    for sid in [17, 18] {
        let endpoint = Endpoint::start(socket.clone(), addr, sid, true, || true, || (1000, false))?;
        let ui = endpoint.handle.clone();
        endpoint.receive(sid - 1, 99, offer.clone());
        endpoint.receive(sid, 1, offer.clone());
        assert_eq!(wait(&ui, Phase::Waiting).await.id, 1);
        ui.accept(1, tmp.path().into());
        wait(&ui, Phase::Receiving).await;
        endpoint.receive(
            sid,
            1,
            Packet::Chunk {
                index: 0,
                block: core_protocol::transfer::Block::Entry {
                    path: String::new(),
                    size: Some(2048),
                },
            },
        );
        endpoint.receive(
            sid,
            1,
            Packet::Chunk {
                index: 1,
                block: core_protocol::transfer::Block::Data(vec![3; 1024]),
            },
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while ui.view().done != 1024 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        drop(endpoint);
        wait(&ui, Phase::Disconnected).await;
        assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    }
    let endpoint = Endpoint::start(socket, addr, 19, false, || true, || (1000, false))?;
    endpoint.negotiate(!FILES);
    endpoint.negotiate(FILES);
    endpoint.receive(19, 2, offer);
    wait(&endpoint.handle, Phase::Disabled).await;
    Ok(())
}

#[tokio::test]
async fn protected_file_loopback() -> anyhow::Result<()> {
    let raw = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    if let Ok(port) = std::env::var("RW_TEST_FILE_CHILD_PORT") {
        let addr = SocketAddr::from(([127, 0, 0, 1], port.parse()?));
        let client = Arc::new(Control::connect(raw, addr, 123).await?);
        client
            .send_to(
                &ControlMessage::ClientHello(Default::default()).to_packet()?,
                addr,
            )
            .await?;
        let mut buf = [0; 256];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf)).await??;
        assert_eq!(&buf[..n], b"ready");
        return exercise(false, client, addr).await;
    }
    let port = raw.local_addr()?.port();
    let socket = Arc::new(Control::server(raw));
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "transfer::tests::protected_file_loopback",
            "--nocapture",
        ])
        .env("RW_TEST_FILE_CHILD_PORT", port.to_string())
        .spawn()?;
    let mut buf = [0; 2048];
    let mut plain = [0; 2048];
    let addr = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let (n, src) = socket.raw.recv_from(&mut buf).await.unwrap();
            if socket
                .incoming(src, 123, &buf[..n], &mut plain)
                .await
                .is_some()
            {
                break src;
            }
        }
    })
    .await?;
    socket.activate(addr, 77);
    socket.send_session(77, b"ready", addr).await?;
    exercise(true, socket, addr).await?;
    assert!(child.wait()?.success());
    Ok(())
}
