use super::MediaReads;
use core_protocol::{ChannelId, ControlMessage, DatagramHeader};
use core_transport::secure::Control;
use std::net::UdpSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket as AsyncSocket;

#[tokio::test]
#[ignore = "release loopback timing with mixed authenticated and rejected media"]
async fn mixed_media_reads() -> anyhow::Result<()> {
    let bind = "127.0.0.1:0";
    let host = Control::server(Arc::new(AsyncSocket::bind(bind).await?));
    let addr = host.raw.local_addr()?;
    let raw = Arc::new(AsyncSocket::bind(bind).await?);
    let client = async {
        let client = Control::connect(raw, addr, 55).await?;
        let hello = ControlMessage::BandwidthTest { step: 0 }.to_packet()?;
        client.send_to(&hello, addr).await?;
        Ok::<_, anyhow::Error>(client)
    };
    let server = async {
        let mut wire = [0; 512];
        loop {
            let (n, src) = host.raw.recv_from(&mut wire).await?;
            if host
                .incoming(src, 55, &wire[..n], &mut [0; 512])
                .await
                .is_some()
            {
                host.activate(src, 42);
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    let (client, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(client, server)
    })
    .await??;
    let raw = UdpSocket::bind(bind)?;
    let target = raw.local_addr()?;
    socket2::SockRef::from(&raw).set_recv_buffer_size(8 * 1024 * 1024)?;
    raw.set_read_timeout(Some(Duration::from_millis(100)))?;
    let rx = client.media(raw);
    let tx = host.media(UdpSocket::bind(bind)?);
    let noise = UdpSocket::bind(bind)?;
    let _timer = core_transport::ScopedTimerPeriod::set(1);
    let sender = std::thread::spawn(move || -> std::io::Result<()> {
        let start = Instant::now();
        for id in 0..100 {
            std::thread::sleep((Duration::from_millis(id * 10)).saturating_sub(start.elapsed()));
            for _ in 0..50 {
                noise.send_to(&[0; 32], target)?;
            }
            for channel in [ChannelId::Video, ChannelId::AudioHostToClient] {
                let header = DatagramHeader::new(42, channel, 0, id as u32, 0, 1, 0, 0);
                tx.send_to(header.as_bytes(), target)?;
            }
        }
        Ok(())
    });
    let start = Instant::now();
    let mut reads = MediaReads::default();
    let mut channels = [0; 2];
    let mut buf = [0; 2048];
    while start.elapsed() < Duration::from_secs(5) && reads.accepted + reads.invalid < 5200 {
        match rx.recv_from_with_wire_len(&mut buf) {
            Ok((n, _, wire_len)) => {
                assert_eq!(n, DatagramHeader::SIZE);
                assert_eq!(wire_len, n + 24);
                let (header, _) = DatagramHeader::parse(&buf[..n])?;
                let audio = header.get_channel()? == ChannelId::AudioHostToClient;
                channels[usize::from(audio)] += 1;
                reads.accepted += 1;
            }
            Err(error) if reads.needs_backoff(error.kind()) => return Err(error.into()),
            Err(_) => {}
        }
    }
    sender.join().unwrap()?;
    println!(
        "video={} audio={} invalid={} elapsed_ms={}",
        channels[0],
        channels[1],
        reads.invalid,
        start.elapsed().as_millis()
    );
    assert_eq!(channels, [100, 100]);
    assert_eq!(reads.invalid, 5000);
    Ok(())
}
