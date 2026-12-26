use super::*;
use crate::{launcher::normalize_endpoint, D3D11Renderer};
use std::net::SocketAddrV4;
use windows::core::w;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE};

fn last_peer() -> Result<(SocketAddrV4, u64), &'static str> {
    if std::env::var("REMOTE_WARD_TEST_LAST_HOST").as_deref() != Ok("1") {
        return Err("Set REMOTE_WARD_TEST_LAST_HOST=1 to test the last saved LAN host");
    }
    let data = std::fs::read(AppConfig::config_path()).map_err(|_| "Cannot read settings")?;
    let config: AppConfig = serde_json::from_slice(&data).map_err(|_| "Cannot load settings")?;
    let endpoint = normalize_endpoint(&config.last_host_ip).ok_or("Missing host")?;
    let peer = endpoint
        .parse::<SocketAddrV4>()
        .ok()
        .filter(|addr| addr.ip().is_private())
        .ok_or("Expected a private IPv4 address")?;
    let token = config
        .client_tokens
        .get(&endpoint)
        .copied()
        .filter(|token| *token != 0)
        .ok_or("No saved credential for last host")?;
    Ok((peer, token))
}

#[tokio::test]
#[ignore = "requests a bandwidth test on the last saved LAN host"]
async fn last_host_downlink() -> Result<(), &'static str> {
    let (peer, token) = last_peer()?;
    for run in 1..=3 {
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            core_transport::bandwidth::measure(&peer.to_string(), token),
        )
        .await
        .map_err(|_| "Downlink test timed out")?
        .map_err(|_| "No sustainable result from the saved host")?;
        println!(
            "run={run} downlink_mbps={:.2} loss_percent={:.2} suggested_mbps={}",
            result.mbps, result.loss_percent, result.recommended_mbps
        );
        if run < 3 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(())
}

struct HiddenWindow(HWND);

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: The test thread owns this HWND and drops the renderer first.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn percentiles(samples: &mut [u64]) -> Option<[u64; 3]> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some([50, 95, 99].map(|p| samples[(samples.len() * p).div_ceil(100) - 1]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "opens a real video session on the last saved LAN host, with a hidden swap chain"]
async fn last_host_video() -> anyhow::Result<()> {
    anyhow::ensure!(std::env::var("REMOTE_WARD_TEST_VIDEO").as_deref() == Ok("1"));
    let (peer, token) = last_peer().map_err(anyhow::Error::msg)?;
    let target = peer.to_string();
    let mut config = AppConfig::default();
    config.client_tokens.insert(target.clone(), token);
    config.stream.stream_size = core_protocol::StreamSize::P720;
    config.stream.target_fps = 30;
    config.stream.bitrate_mbps = 8;
    config.stream.auto_codec = false;
    config.stream.preferred_codec = VideoCodec::H264;
    config.stream.audio_enabled = std::env::var("REMOTE_WARD_TEST_AUDIO").as_deref() == Ok("1");
    config.stream.mic_auto_enable = false;
    config.clipboard = false;
    host_server::init_dpi();
    // SAFETY: STATIC is a predefined Windows class. The window stays hidden on this thread.
    let window = HiddenWindow(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1280,
            720,
            None,
            None,
            None,
            None,
        )?
    });
    let mut renderer = D3D11Renderer::new(window.0, 1280, 720)?;
    renderer.set_fastsync_enabled(config.fastsync_tearing);
    let probe = Arc::new(DecoderProbe::new(renderer.device().clone()));
    let session = spawn_streaming_pipeline(
        target,
        &config,
        (1280, 720, 60, 1.0),
        probe,
        Arc::new(AtomicBool::new(true)),
        Arc::new(Notify::new()),
        None,
    )
    .await
    .map_err(|_| anyhow::anyhow!("Could not start video session"))?;
    let result = sample_video(&session, &mut renderer).await;
    let _ = session.control_tx.send(ControlMessage::Disconnect {
        session_id: session.session_id,
        reason: "diagnostics_complete".into(),
    });
    drop(session);
    tokio::time::sleep(Duration::from_millis(300)).await;
    result
}

async fn sample_video(
    session: &StreamingSession,
    renderer: &mut D3D11Renderer,
) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut last = start;
    let mut report = None;
    let mut frames = Vec::new();
    let mut gaps = Vec::new();
    let mut decode = Vec::new();
    let mut render = Vec::new();
    let mut gpu = 0;
    while start.elapsed() < Duration::from_secs(20) {
        anyhow::ensure!(
            session.is_running.load(Ordering::Acquire),
            "Session ended early"
        );
        let sample = *session.metrics.network.lock();
        if sample.received_at != report {
            report = sample.received_at;
            println!(
                "udp_video_kbps={} udp_audio_kbps={} assembled_kbps={} audio_packets={} audio_gap_ms={} frames={}/{}/{} evicted={} audio_queue_ms={} plc={} underruns={} audio_drops={} audio_errors={} audio_resets={}",
                sample.video_kbps, sample.audio_kbps, session.metrics.kbps.load(Ordering::Relaxed),
                sample.audio_packets, sample.audio_gap_ms,
                sample.assembled, sample.decoded, sample.presented, sample.evicted,
                session.sound.queue_ms.load(Ordering::Relaxed), session.sound.concealed.load(Ordering::Relaxed),
                session.sound.underruns.load(Ordering::Relaxed), session.sound.dropped.load(Ordering::Relaxed),
                session.sound.decode_errors.load(Ordering::Relaxed), session.sound.discontinuities.load(Ordering::Relaxed)
            );
            println!(
                "t_ms={} rtt_us={} jitter_ms={:.2} accepted_media={} invalid_media={} expected={} missing={} repaired={} nacks={} capture_us={} encode_us={}",
                start.elapsed().as_millis(), session.current_rtt_us.load(Ordering::Relaxed),
                sample.jitter_ms, sample.accepted_media, sample.invalid_media,
                sample.expected, sample.missing, sample.repaired,
                sample.nacks, sample.capture_us, sample.encode_us
            );
        }
        session.frame_queue.drain_into(&mut frames);
        for frame in frames.drain(..) {
            let draw = Instant::now();
            let drawn = match frame.payload {
                StreamFrameData::Cpu { data } => {
                    let result = renderer.draw_nv12(&data, frame.width, frame.height)?;
                    let _ = session.buf_pool_tx.try_send(data);
                    result
                }
                StreamFrameData::Gpu {
                    texture,
                    subresource,
                    lease,
                    crop,
                } => {
                    gpu += 1;
                    let result = renderer.draw_nv12_texture(
                        &texture,
                        subresource,
                        crop,
                        frame.width,
                        frame.height,
                    )?;
                    drop(lease);
                    result
                }
            };
            anyhow::ensure!(drawn && renderer.present()?, "Frame not presented");
            session.metrics.presented.fetch_add(1, Ordering::Relaxed);
            let now = Instant::now();
            if decode.is_empty() {
                println!(
                    "{} {:?} {}x{}",
                    session.startup.summary(now),
                    sample.codec,
                    frame.width,
                    frame.height
                );
            } else {
                gaps.push(now.duration_since(last).as_micros() as u64);
            }
            last = now;
            decode.push(frame.latency_us);
            let elapsed = now.duration_since(draw).as_micros() as u64;
            render.push(elapsed);
            session
                .metrics
                .decode_us
                .store(frame.latency_us as u32, Ordering::Relaxed);
            session
                .metrics
                .render_us
                .store(elapsed as u32, Ordering::Relaxed);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    anyhow::ensure!(!decode.is_empty(), "No frames decoded");
    println!(
        "frames={} gpu={} max_gap_us={:?} tail_ms={} p50/p95/p99 gap_us={:?} decode_us={:?} draw_present_us={:?}",
        decode.len(), gpu, gaps.iter().copied().max(), last.elapsed().as_millis(),
        percentiles(&mut gaps), percentiles(&mut decode), percentiles(&mut render)
    );
    Ok(())
}
