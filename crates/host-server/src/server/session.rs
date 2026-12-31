use super::*;
pub(super) fn select_codec(
    hello: &core_protocol::ClientHello,
    mut open: impl FnMut(VideoCodec) -> bool,
) -> Option<VideoCodec> {
    let mut candidates = [VideoCodec::H264, VideoCodec::HEVC];
    if hello.preferred_codec == Some(VideoCodec::HEVC) {
        candidates.reverse();
    }
    candidates
        .into_iter()
        .find(|c| hello.supported_codecs.contains(c) && open(*c))
}

pub(super) fn source_pixel(pixel: u32, coded: u32, source: u32) -> u32 {
    if coded < 2 || source < 2 {
        return 0;
    }
    let span = u64::from(coded - 1);
    ((u64::from(pixel.min(coded - 1)) * u64::from(source - 1) + span / 2) / span) as u32
}

pub(super) fn startup_rate(ceiling: u32) -> u32 {
    ceiling.min(CongestionConfig::default().initial_bitrate_kbps)
}

pub(super) fn initial_video_budget(bitrate_kbps: u32, fps: u32) -> u32 {
    let audio = crate::audio::reserve_kbps(INITIAL_HOST_AUDIO_ENABLED, false);
    super::video_payload_kbps(bitrate_kbps.saturating_sub(audio), fps)
}

#[test]
fn startup_preserves_low_limits_and_probes_up_to_the_requested_ceiling() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    assert_eq!(startup_rate(8000), 8000);
    let initial = startup_rate(100_000);
    assert!(initial < 100_000);
    start_congestion(&state, initial, 100_000);
    let mut cc = state.congestion.write();
    assert!(cc.update_feedback(3000, 0.) > initial);
    let reduced = cc.update_feedback(3000, 0.20);
    cc.set_bitrate_ceiling(90_000);
    assert_eq!(cc.current_bitrate_kbps(), reduced);
}

#[test]
fn encoder_probe_matches_first_frame_budget_with_default_audio() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    for fps in [15, 60, 144] {
        state.target_fps.store(fps, Ordering::Relaxed);
        for rate in [1_000, 15_000, 100_000] {
            start_congestion(&state, startup_rate(rate), rate);
            let probe = initial_video_budget(startup_rate(rate), fps);
            let live = supervisor::video_budget(&state);
            assert_eq!(probe, live, "{rate} kbps at {fps} FPS");
            state.host_audio_enabled.store(false, Ordering::Release);
            let muted = supervisor::video_budget(&state);
            assert_eq!(muted, super::video_payload_kbps(startup_rate(rate), fps));
            assert!(probe > 0 && probe < muted);
            state.host_audio_enabled.store(true, Ordering::Release);
            assert_eq!(supervisor::video_budget(&state), probe);
            assert_eq!(state.congestion.read().bitrate_ceiling(), rate);
        }
    }
}

pub(super) struct PreparedSession {
    pub sid: u64,
    pub codec: VideoCodec,
    pub dimensions: (u32, u32),
    previous: u64,
    candidate: Option<Pipeline>,
    src: SocketAddr,
    video_addr: SocketAddr,
    size: StreamSize,
    bitrate_kbps: u32,
    fps: u32,
}

impl Drop for PreparedSession {
    fn drop(&mut self) {
        if let Some(candidate) = self.candidate.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || drop(candidate));
            }
        }
    }
}

fn reconnect_codec(state: &ServerState, slot: &Pipeline, fps: u32) -> Option<VideoCodec> {
    if !state.reconnect_pending(Instant::now()) || state.target_fps.load(Ordering::Relaxed) != fps {
        return None;
    }
    slot.resumable_codec()
}

pub(super) fn prepare_session(
    state: &ServerState,
    video: &Mutex<Pipeline>,
    hello: &core_protocol::ClientHello,
    src: SocketAddr,
    (expected_token, expected_session, pending): (u64, u64, impl Fn() -> bool),
    fps: u32,
    (requested_rate, size): (Option<u32>, StreamSize),
) -> Result<PreparedSession, &'static str> {
    if hello.protocol_version != u32::from(PROTOCOL_VERSION) {
        return Err("incompatible protocol");
    }
    let bitrate_kbps = requested_rate.unwrap_or(state.initial_bitrate_kbps);
    if !(core_protocol::MIN_VIDEO_KBPS..=core_protocol::MAX_VIDEO_KBPS).contains(&bitrate_kbps) {
        return Err("invalid video rate");
    }
    if !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&fps) {
        return Err("invalid frame rate");
    }
    if hello.screen_width == 0
        || hello.screen_height == 0
        || !hello.dpi_scale.is_finite()
        || hello.dpi_scale <= 0.0
    {
        return Err("invalid display");
    }
    if expected_token == 0 || !constant_time_eq_u64(expected_token, hello.client_token) {
        return Err("invalid token");
    }
    let slot = video.lock();
    let _guard = state.session_lifecycle_lock.lock();
    if !state.is_running.load(Ordering::Acquire) {
        return Err("host stopping");
    }
    if state.session_id.load(Ordering::Acquire) != expected_session || !pending() {
        return Err("expired handshake");
    }
    let endpoint = *state.client_control_endpoint.read();
    let elapsed = state.last_client_activity.lock().elapsed();
    should_accept_client_hello(expected_token, hello.client_token, endpoint, src, elapsed)?;
    if !state.capture_primed.load(Ordering::Acquire) {
        return Err(encoder_setup::CAPTURE_PENDING);
    }
    let (w, h) = slot.dimensions().ok_or(encoder_setup::CAPTURE_PENDING)?;
    if !core_protocol::valid_stream_size(w, h) {
        return Err("invalid capture dimensions");
    }
    let (w, h) = size.fit((w, h));
    let video_addr = if hello.video_port == 0 {
        src
    } else {
        SocketAddr::new(src.ip(), hello.video_port)
    };
    let active = expected_session;
    let plan = |sid, codec, candidate| PreparedSession {
        sid,
        codec,
        candidate,
        previous: active,
        dimensions: (w, h),
        src,
        video_addr,
        size,
        bitrate_kbps,
        fps,
    };
    if active != 0
        && endpoint == Some(src)
        && *state.client_endpoint.read() == Some(video_addr)
        && state.target_fps.load(Ordering::Relaxed) == fps
        && slot.limit() == size
        && requested_rate.is_none_or(|rate| rate == state.congestion.read().bitrate_ceiling())
        && slot
            .codec()
            .is_some_and(|codec| hello.supported_codecs.contains(&codec))
        && elapsed < Duration::from_secs(2)
    {
        return Ok(plan(active, slot.codec().ok_or("no common encoder")?, None));
    }
    let sid = generate_nonzero_random_u64().map_err(|_| "session ID unavailable")?;
    if active == 0 && slot.limit() == size {
        if let Some(codec) = reconnect_codec(state, &slot, fps)
            .filter(|&codec| select_codec(hello, |_| true) == Some(codec))
        {
            return Ok(plan(sid, codec, None));
        }
    }
    let mut candidate = slot.candidate(size);
    drop(slot);
    drop(_guard);
    let current = || {
        pending()
            && state.is_running.load(Ordering::Acquire)
            && state.session_id.load(Ordering::Acquire) == active
    };
    let codec = select_codec(hello, |codec| {
        match candidate.prepare_while(
            Settings {
                codec,
                fps,
                bitrate_kbps: initial_video_budget(startup_rate(bitrate_kbps), fps),
            },
            current,
        ) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(stage = "encoder_prepare", ?codec, width = w, height = h,
                    fps, bitrate_kbps, ?size, %error, "encoder unavailable");
                false
            }
        }
    });
    if !current() {
        return Err("expired encoder probe");
    }
    let codec = codec.ok_or("no common encoder")?;
    Ok(plan(sid, codec, Some(candidate)))
}

pub(super) const SESSION_TAKEOVER_TIMEOUT: Duration =
    Duration::from_millis(core_protocol::HOST_SESSION_EXPIRE_MS);

fn drop_mic_off_thread(mic: Option<crate::mic_output::VirtualMicPlayer>) {
    let Some(mic) = mic else { return };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        drop(handle.spawn_blocking(move || drop(mic)));
    } else {
        drop(mic);
    }
}

impl PreparedSession {
    pub(super) async fn commit(
        &mut self,
        state: &ServerState,
        video: &Mutex<Pipeline>,
        deadline: Instant,
        mut reply: impl FnMut() -> std::io::Result<()>,
        mut activate: impl FnMut(bool),
    ) -> std::io::Result<()> {
        use std::io::ErrorKind;
        loop {
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            match self.try_commit(state, video, &mut reply, &mut activate) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                result => return result,
            }
        }
    }

    fn try_commit(
        &mut self,
        state: &ServerState,
        video: &Mutex<Pipeline>,
        reply: impl FnOnce() -> std::io::Result<()>,
        activate: impl FnOnce(bool),
    ) -> std::io::Result<()> {
        use std::io::ErrorKind;
        let mut slot = video.try_lock().ok_or(ErrorKind::WouldBlock)?;
        let _guard = state
            .session_lifecycle_lock
            .try_lock()
            .ok_or(ErrorKind::WouldBlock)?;
        if !state.is_running.load(Ordering::Acquire)
            || !state.capture_primed.load(Ordering::Acquire)
            || state.session_id.load(Ordering::Acquire) != self.previous
            || (self.previous != 0
                && state
                    .client_control_endpoint
                    .read()
                    .is_some_and(|p| p != self.src)
                && state.last_client_activity.lock().elapsed() <= SESSION_TAKEOVER_TIMEOUT)
        {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        let replacement = self.previous == 0 || self.candidate.is_some();
        if let Some(candidate) = self.candidate.as_mut() {
            if !slot.install_after(candidate, reply)? {
                return Err(ErrorKind::ConnectionAborted.into());
            }
        } else {
            let codec = if replacement {
                reconnect_codec(state, &slot, self.fps)
            } else {
                slot.codec()
            };
            if codec != Some(self.codec)
                || slot.limit() != self.size
                || slot.dimensions().map(|d| self.size.fit(d)) != Some(self.dimensions)
            {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            reply()?;
        }
        let retired_mic = if replacement {
            state.session_id.store(0, Ordering::SeqCst);
            self.configure(state)
        } else {
            None
        };
        activate(replacement);
        *state.last_client_activity.lock() = Instant::now();
        state.force_keyframe.store(true, Ordering::Release);
        state.session_id.store(self.sid, Ordering::Release);
        state.keyframe_notify.notify_one();
        drop(_guard);
        drop(slot);
        drop_mic_off_thread(retired_mic);
        Ok(())
    }

    fn configure(&self, state: &ServerState) -> Option<crate::mic_output::VirtualMicPlayer> {
        // A replacement session needs its own explicit microphone request.
        let retired_mic = state.virtual_mic.lock().take();
        if let Some(mic) = &retired_mic {
            mic.clear();
        }
        *state.last_held_input.lock() = None;
        *state.stream_ceiling.write() = self.size;
        state.capture_us.store(0, Ordering::Relaxed);
        state.encode_us.store(0, Ordering::Relaxed);
        *state.stream_size.write() = self.size;
        *state.client_control_endpoint.write() = Some(self.src);
        *state.client_endpoint.write() = Some(self.video_addr);
        *state.selected_codec.write() = self.codec;
        start_congestion(state, startup_rate(self.bitrate_kbps), self.bitrate_kbps);
        state.target_fps.store(self.fps, Ordering::Relaxed);
        state.local_cursor_enabled.store(false, Ordering::Release);
        state.reset_cursor_session_locked();
        state.session_lost.store(false, Ordering::Release);
        *state.reconnect_until.lock() = None;
        state
            .host_audio_enabled
            .store(INITIAL_HOST_AUDIO_ENABLED, Ordering::Release);
        retired_mic
    }
}

#[tokio::test]
async fn expired_or_superseded_preparation_cannot_reply_or_activate() {
    use std::io::ErrorKind;
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.capture_primed.store(true, Ordering::Release);
    let video = Mutex::new(Pipeline::default());
    let src = SocketAddr::from(([127, 0, 0, 1], 8080));
    let mut plan = PreparedSession {
        sid: 8,
        previous: 0,
        candidate: Some(Pipeline::default()),
        src,
        video_addr: src,
        size: StreamSize::Native,
        codec: VideoCodec::H264,
        dimensions: (1280, 720),
        bitrate_kbps: 10_000,
        fps: 60,
    };
    let no_reply = || panic!("stale reply");
    let no_activation = |_| panic!("stale activation");
    {
        let _locked = video.lock();
        let result = plan.try_commit(&state, &video, no_reply, no_activation);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::WouldBlock);
    }
    let result = plan
        .commit(&state, &video, Instant::now(), no_reply, no_activation)
        .await;
    assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    assert_eq!(state.session_id.load(Ordering::Acquire), 0);
    state.session_id.store(9, Ordering::Release);
    let result = plan.try_commit(&state, &video, no_reply, no_activation);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::ConnectionAborted);
    assert_eq!(state.session_id.load(Ordering::Acquire), 9);
    assert!(state.client_control_endpoint.read().is_none());
}

/// Сравнение двух 64-битных токенов за постоянное время (защита от timing-атак).
#[inline(never)]
pub(super) fn constant_time_eq_u64(a: u64, b: u64) -> bool {
    let mut diff = std::hint::black_box(a ^ b);
    diff |= diff >> 32;
    diff |= diff >> 16;
    diff |= diff >> 8;
    diff |= diff >> 4;
    diff |= diff >> 2;
    diff |= diff >> 1;
    (diff & 1) == 0
}

/// Криптостойкая генерация ненулевого `u64` через `getrandom::getrandom`.
pub(super) fn generate_nonzero_random_u64() -> Result<u64, String> {
    let mut buf = [0u8; 8];
    for _ in 0..16 {
        getrandom::getrandom(&mut buf).map_err(|e| format!("getrandom failed: {e}"))?;
        let val = u64::from_le_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
    Err("CSPRNG repeatedly produced zero".to_string())
}

pub(super) fn parse_auth_token_from_json(content: &str) -> Option<u64> {
    let obj: serde_json::Value = serde_json::from_str(content).ok()?;
    let token = obj
        .get("host_auth_token")
        .or_else(|| obj.get("auth_token"))?;
    if token.is_object() {
        return match crate::credentials::decode::<u64>(token.clone()) {
            Ok(v) if v != 0 => Some(v),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(%error, "failed to decode stored host credential");
                None
            }
        };
    }
    token
        .as_u64()
        .filter(|n| *n != 0)
        .or_else(|| HostConfig::parse_auth_token_str(token.as_str()?))
}

pub(super) fn active_pong(
    state: &ServerState,
    src: SocketAddr,
    session_id: u64,
    sequence: u32,
    send_timestamp_us: u64,
) -> Option<ControlMessage> {
    let _guard = state.session_lifecycle_lock.lock();
    (state.is_running.load(Ordering::Acquire)
        && session_id != 0
        && session_id == state.session_id.load(Ordering::Acquire)
        && is_exact_endpoint(*state.client_control_endpoint.read(), src))
    .then_some(ControlMessage::Pong {
        session_id,
        sequence,
        send_timestamp_us,
    })
}

pub(super) fn retire_for_shutdown(state: &ServerState) -> Option<(u64, SocketAddr)> {
    let (sid, addr, retired_mic) = {
        let _guard = state.session_lifecycle_lock.lock();
        let sid = state.session_id.swap(0, Ordering::AcqRel);
        state.reset_cursor_session_locked();
        let addr = state.client_control_endpoint.write().take();
        *state.client_endpoint.write() = None;
        let retired_mic = state.virtual_mic.lock().take();
        if let Some(mic) = &retired_mic {
            mic.clear();
        }
        (sid, addr, retired_mic)
    };
    drop_mic_off_thread(retired_mic);
    addr.filter(|_| sid != 0).map(|addr| (sid, addr))
}

pub(super) fn is_exact_endpoint(endpoint: Option<SocketAddr>, src: SocketAddr) -> bool {
    endpoint.is_some_and(|ep| ep == src)
}

/// Проверка допуска пакета `HOLE_PUNCH` на видеосокет:
/// требуется активная сессия (`expected_sid != 0`), установленный `client_control_endpoint`,
/// совпадение IP и точное совпадение `session_id`.
pub(super) fn should_accept_hole_punch(
    expected_sid: u64,
    packet_sid: u64,
    client_control_endpoint: Option<SocketAddr>,
    src: SocketAddr,
) -> bool {
    if expected_sid == 0 || packet_sid != expected_sid {
        return false;
    }
    match client_control_endpoint {
        Some(ctrl) => src.ip() == ctrl.ip(),
        None => false,
    }
}

/// Проверка допуска `ClientHello`: ненулевой токен (constant-time) и отсутствие чужой активной сессии.
pub(super) fn should_accept_client_hello(
    expected_token: u64,
    client_token: u64,
    existing_ctrl: Option<SocketAddr>,
    src: SocketAddr,
    last_activity_elapsed: Duration,
) -> Result<(), &'static str> {
    if expected_token == 0 || !constant_time_eq_u64(client_token, expected_token) {
        return Err("неверный или пустой auth_token");
    }

    let can_accept = match existing_ctrl {
        None => true,
        Some(existing) if existing == src => true,
        Some(_) => last_activity_elapsed > SESSION_TAKEOVER_TIMEOUT,
    };
    if !can_accept {
        return Err("уже есть активная сессия");
    }

    Ok(())
}

pub(super) fn retire_session(
    state: &ServerState,
    expected_sid: u64,
    timeout: Option<Duration>,
    release: impl FnOnce(),
) -> bool {
    let retired_mic = {
        let _session_guard = state.session_lifecycle_lock.lock();
        if timeout.is_some_and(|limit| state.last_client_activity.lock().elapsed() <= limit) {
            return false;
        }

        if expected_sid != 0 {
            if state
                .session_id
                .compare_exchange(expected_sid, 0, Ordering::SeqCst, Ordering::Acquire)
                .is_err()
            {
                return false;
            }
        } else if state.session_id.load(Ordering::Acquire) != 0 {
            return false;
        }

        *state.client_endpoint.write() = None;
        *state.client_control_endpoint.write() = None;
        state.reset_cursor_session_locked();
        if timeout.is_some() {
            state.note_disconnect_locked(None, Instant::now());
        }
        let retired_mic = state.virtual_mic.lock().take();
        if let Some(mic) = &retired_mic {
            mic.clear();
        }
        reset_session_congestion(state);
        *state.last_held_input.lock() = None;
        release();
        retired_mic
    };
    drop_mic_off_thread(retired_mic);
    true
}

#[inline]
pub(super) fn clamp_target_fps(fps: u32) -> u32 {
    fps.clamp(core_protocol::MIN_FPS, core_protocol::MAX_FPS)
}

#[inline]
pub(super) fn negotiate_client_fps(requested_fps: u32, fallback_fps: u32) -> u32 {
    if requested_fps > 0 {
        clamp_target_fps(requested_fps)
    } else {
        clamp_target_fps(fallback_fps)
    }
}

pub(super) fn reset_session_congestion(state: &ServerState) {
    start_congestion(
        state,
        state.initial_bitrate_kbps,
        state.initial_bitrate_kbps,
    );
}

pub(super) fn start_congestion(state: &ServerState, initial_bitrate: u32, ceiling: u32) {
    let cc_config = CongestionConfig {
        initial_bitrate_kbps: initial_bitrate,
        max_bitrate_kbps: ceiling,
        ..Default::default()
    };
    *state.congestion.write() = CongestionController::new(cc_config);
    state.video_packets_sent_window.store(0, Ordering::Relaxed);
    state.audio_packets_sent_window.store(0, Ordering::Relaxed);
    state.audio_send_errors_window.store(0, Ordering::Relaxed);
    state
        .target_bitrate_kbps
        .store(initial_bitrate, Ordering::SeqCst);
}

#[test]
fn replacement_session_aborts_if_previous_client_was_active_during_probe() {
    use std::io::ErrorKind;
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.capture_primed.store(true, Ordering::Release);
    let video = Mutex::new(Pipeline::default());
    let client_a: SocketAddr = "127.0.0.1:41001".parse().unwrap();
    let client_b: SocketAddr = "127.0.0.1:41002".parse().unwrap();
    state.session_id.store(7, Ordering::Release);
    *state.client_control_endpoint.write() = Some(client_a);
    *state.last_client_activity.lock() = Instant::now() - Duration::from_secs(3);
    let mut plan = PreparedSession {
        sid: 8,
        previous: 7,
        candidate: Some(Pipeline::default()),
        src: client_b,
        video_addr: client_b,
        size: StreamSize::Native,
        codec: VideoCodec::H264,
        dimensions: (1280, 720),
        bitrate_kbps: 10_000,
        fps: 60,
    };
    let result = plan.try_commit(
        &state,
        &video,
        || panic!("stale reply"),
        |_| panic!("stale activation"),
    );
    assert_eq!(result.unwrap_err().kind(), ErrorKind::ConnectionAborted);
    assert_eq!(state.session_id.load(Ordering::Acquire), 7);
    assert_eq!(*state.client_control_endpoint.read(), Some(client_a));
}

#[test]
fn reconnect_reuses_the_ready_encoder_but_replaces_the_session() {
    use host_encode::{Encoder, EncoderFactory, InputFormat};
    use windows::core::Interface;
    use windows::Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_WARP,
        Direct3D11::*,
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    };

    struct Mock;
    impl EncoderFactory for Mock {
        fn open(
            &self,
            _: &ID3D11Device,
            _: (u32, u32),
            _: InputFormat,
            _: Settings,
        ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>, EncodeError> {
            Ok(Box::new(Mock))
        }
    }
    impl Encoder<ID3D11Texture2D> for Mock {
        fn reconfigure(&mut self, _: Settings) -> Result<(), EncodeError> {
            Ok(())
        }
        fn encode(
            &mut self,
            _: &ID3D11Texture2D,
            refresh: bool,
            _: bool,
            bytes: &mut Vec<u8>,
        ) -> Result<(bool, u64), EncodeError> {
            bytes.push(1);
            Ok((refresh, 1))
        }
    }

    let mut device = None;
    let mut texture = None;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    // SAFETY: The test owns the WARP device and its texture on this thread.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
        let device = device.as_ref().unwrap();
        let ctx = device.GetImmediateContext().unwrap();
        let _ = ctx
            .cast::<ID3D11Multithread>()
            .unwrap()
            .SetMultithreadProtected(true);
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .unwrap();
    }
    let video = Mutex::new(Pipeline::new(Box::new(Mock), false));
    video
        .lock()
        .bind(&CaptureFrame {
            texture: texture.as_ref().unwrap(),
            device: device.as_ref().unwrap(),
            size: (64, 64),
            reusable: true,
        })
        .unwrap();
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let prepare = |port, fps| {
        prepare_session(
            &state,
            &video,
            &core_protocol::ClientHello {
                client_token: 42,
                video_port: port,
                ..Default::default()
            },
            SocketAddr::from(([127, 0, 0, 1], port)),
            (42, 0, || true),
            fps,
            (Some(15_000), StreamSize::Native),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut first = encoder_setup::with_capture(&|| Instant::now() < deadline, || {
        let result = prepare(41001, 60);
        if !state.capture_primed.swap(true, Ordering::AcqRel) {
            assert_eq!(
                result.as_ref().err().copied(),
                Some(encoder_setup::CAPTURE_PENDING)
            );
        }
        result
    })
    .unwrap();
    assert!(first.candidate.is_some());
    first
        .try_commit(&state, &video, || Ok(()), |replace| assert!(replace))
        .unwrap();
    assert!(retire_session(&state, first.sid, None, || {
        state.note_disconnect_locked(Some("client_auto_reconnect"), Instant::now());
    }));
    assert!(prepare(41002, 30).unwrap().candidate.is_some());
    let mut next = prepare(41002, 60).unwrap();
    assert!(next.candidate.is_none());
    assert_ne!(next.sid, first.sid);
    state.force_keyframe.store(false, Ordering::Release);
    next.try_commit(&state, &video, || Ok(()), |replace| assert!(replace))
        .unwrap();
    assert_eq!(state.session_id.load(Ordering::Acquire), next.sid);
    assert_eq!(*state.client_endpoint.read(), Some(next.video_addr));
    assert!(state.force_keyframe.load(Ordering::Acquire));
    assert!(!state.reconnect_pending(Instant::now()));
}

#[test]
fn configure_resets_cursor_and_session_lost_flags() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let src: SocketAddr = "127.0.0.1:41003".parse().unwrap();
    state.local_cursor_enabled.store(true, Ordering::Release);
    state.cursor_cap_session.store(11, Ordering::Release);
    state.separate_cursor_flag.store(true, Ordering::Release);
    state.cursor_stream.lock().queue_update(
        11,
        CursorUpdate {
            shape: Some(CapturedCursorShape {
                shape_id: 0x42,
                width: 8,
                height: 8,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba: vec![0; 8 * 8 * 4],
            }),
            x: 1,
            y: 2,
            visible: true,
        },
    );
    state.note_disconnect_locked(Some("client_auto_reconnect"), Instant::now());
    let plan = PreparedSession {
        sid: 12,
        previous: 11,
        candidate: None,
        src,
        video_addr: src,
        size: StreamSize::P720,
        codec: VideoCodec::H264,
        dimensions: (1280, 720),
        bitrate_kbps: 15_000,
        fps: 60,
    };
    let _ = plan.configure(&state);
    assert!(!state.local_cursor_enabled.load(Ordering::Acquire));
    assert_eq!(state.cursor_cap_session.load(Ordering::Acquire), 0);
    assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
    assert!(state.cursor_stream.lock().take_pending_shape(11).is_none());
    assert!(!state.session_lost.load(Ordering::Acquire));
    assert!(!state.reconnect_pending(Instant::now()));
    assert_eq!(*state.client_control_endpoint.read(), Some(src));
    assert_eq!(*state.client_endpoint.read(), Some(src));
    assert_eq!(*state.stream_size.read(), StreamSize::P720);
}
