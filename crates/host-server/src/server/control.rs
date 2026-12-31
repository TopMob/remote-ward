use super::*;
mod feedback;
mod input;
use core_transport::congestion::DelaySignal;

const CONTROL_PLAIN_BUF: usize = 1 + core_protocol::MAX_CONTROL_PACKET_SIZE as usize;
const CONTROL_WIRE_BUF: usize = CONTROL_PLAIN_BUF + 24;
const CLIENT_KEYFRAME_COOLDOWN: Duration = Duration::from_millis(250);

fn disconnect_client(
    state: &ServerState,
    socket: &core_transport::secure::Control,
    sid: u64,
    reason: &str,
    release: impl FnOnce(),
) -> bool {
    retire_session(state, sid, None, || {
        state.note_disconnect_locked(Some(reason), Instant::now());
        release();
        socket.clear_active();
    })
}

fn is_local_lan_ip(ip: std::net::IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn validate_incoming_control(msg: &ControlMessage, fallback_fps: u32) -> Result<(), &'static str> {
    match msg {
        ControlMessage::ClientHello(hello)
            if !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&hello.target_fps) =>
        {
            let mut clamped = hello.clone();
            clamped.target_fps = negotiate_client_fps(hello.target_fps, fallback_fps);
            ControlMessage::ClientHello(clamped).validate()
        }
        ControlMessage::ClientHelloWithRate { hello, video_kbps }
            if !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&hello.target_fps) =>
        {
            let mut clamped = hello.clone();
            clamped.target_fps = negotiate_client_fps(hello.target_fps, fallback_fps);
            ControlMessage::ClientHelloWithRate {
                hello: clamped,
                video_kbps: *video_kbps,
            }
            .validate()
        }
        ControlMessage::ClientHelloWithSize {
            hello,
            video_kbps,
            size,
        } if !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&hello.target_fps) => {
            let mut clamped = hello.clone();
            clamped.target_fps = negotiate_client_fps(hello.target_fps, fallback_fps);
            ControlMessage::ClientHelloWithSize {
                hello: clamped,
                video_kbps: *video_kbps,
                size: *size,
            }
            .validate()
        }
        _ => msg.validate(),
    }
}

fn ceiling_allows(ceiling: StreamSize, size: StreamSize) -> bool {
    matches!(
        (ceiling, size),
        (StreamSize::Native, _) | (StreamSize::P720, StreamSize::P720) | (_, StreamSize::P540)
    )
}
#[derive(Default)]
struct AutomaticRefresh {
    last: Option<(u64, Instant)>,
    clean: u8,
}

impl AutomaticRefresh {
    fn requested(&mut self, sid: u64, now: Instant) {
        self.last = Some((sid, now));
        self.clean = 0;
    }

    fn observe(&mut self, sid: u64, now: Instant, wanted: bool, clean: bool) -> bool {
        if self.last.is_some_and(|(previous, _)| previous != sid) {
            *self = Self::default();
        }
        if wanted {
            let allowed = self.last.is_none_or(|(_, at)| {
                self.clean >= 3 && now.saturating_duration_since(at) >= Duration::from_millis(500)
            });
            if allowed {
                self.requested(sid, now);
            } else if self.clean < 3 {
                self.clean = 0;
            }
            return allowed;
        }
        if self.clean < 3 {
            self.clean = if clean { self.clean + 1 } else { 0 };
        }
        false
    }
}

#[derive(Default)]
struct ClientKeyframeCooldown {
    last: Option<(u64, Instant)>,
}

impl ClientKeyframeCooldown {
    fn allow(&mut self, sid: u64, now: Instant) -> bool {
        if sid == 0 {
            return false;
        }
        if self.last.is_some_and(|(previous, at)| {
            previous == sid && now.saturating_duration_since(at) < CLIENT_KEYFRAME_COOLDOWN
        }) {
            return false;
        }
        self.last = Some((sid, now));
        true
    }
}

fn handle_client_keyframe_request(
    cooldown: &mut ClientKeyframeCooldown,
    automatic_refresh: &mut AutomaticRefresh,
    state: &ServerState,
    active_sid: u64,
    now: Instant,
) -> bool {
    if !cooldown.allow(active_sid, now) {
        return false;
    }
    automatic_refresh.requested(active_sid, now);
    state.force_keyframe.store(true, Ordering::SeqCst);
    state.keyframe_notify.notify_one();
    true
}

fn apply_local_cursor(state: &ServerState, active_sid: u64, enabled: bool) -> bool {
    let updated = {
        let _guard = state.session_lifecycle_lock.lock();
        if state.session_id.load(Ordering::Acquire) != active_sid {
            false
        } else {
            let prev = state.local_cursor_enabled.swap(enabled, Ordering::SeqCst);
            if prev != enabled {
                state.cursor_stream.lock().reset_keep_fallback(active_sid);
            }
            state.sync_separate_cursor_locked();
            true
        }
    };
    if updated {
        state.cursor_notify.notify_one();
        state.keyframe_notify.notify_one();
    }
    updated
}

#[cfg(test)]
async fn take_notify_permit(notify: &tokio::sync::Notify) -> bool {
    tokio::select! {
        biased;
        _ = notify.notified() => true,
        _ = std::future::ready(()) => false,
    }
}

#[tokio::test]
async fn client_keyframe_request_cooldown_throttles_bursts_and_resets_per_session() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.force_keyframe.store(false, Ordering::Release);
    let mut cooldown = ClientKeyframeCooldown::default();
    let mut refresh = AutomaticRefresh::default();
    let start = Instant::now();

    assert!(!handle_client_keyframe_request(
        &mut cooldown,
        &mut refresh,
        &state,
        0,
        start,
    ));
    assert!(!state.force_keyframe.load(Ordering::Acquire));
    assert!(refresh.last.is_none());
    assert!(!take_notify_permit(&state.keyframe_notify).await);

    assert!(handle_client_keyframe_request(
        &mut cooldown,
        &mut refresh,
        &state,
        7,
        start,
    ));
    assert!(state.force_keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(refresh.last, Some((7, start)));
    assert_eq!(refresh.clean, 0);
    assert!(take_notify_permit(&state.keyframe_notify).await);

    assert!(!refresh.observe(7, start + Duration::from_millis(100), false, true));
    assert!(!refresh.observe(7, start + Duration::from_millis(150), false, true));
    assert_eq!(refresh.clean, 2);

    for offset_ms in [10, 249] {
        assert!(!handle_client_keyframe_request(
            &mut cooldown,
            &mut refresh,
            &state,
            7,
            start + Duration::from_millis(offset_ms),
        ));
        assert!(!state.force_keyframe.load(Ordering::Acquire));
        assert_eq!(refresh.last, Some((7, start)));
        assert_eq!(refresh.clean, 2);
        assert!(!take_notify_permit(&state.keyframe_notify).await);
    }

    let second = start + CLIENT_KEYFRAME_COOLDOWN;
    assert!(handle_client_keyframe_request(
        &mut cooldown,
        &mut refresh,
        &state,
        7,
        second,
    ));
    assert!(state.force_keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(refresh.last, Some((7, second)));
    assert_eq!(refresh.clean, 0);
    assert!(take_notify_permit(&state.keyframe_notify).await);

    let next_session = second + Duration::from_millis(10);
    assert!(handle_client_keyframe_request(
        &mut cooldown,
        &mut refresh,
        &state,
        8,
        next_session,
    ));
    assert!(state.force_keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(refresh.last, Some((8, next_session)));
    assert!(take_notify_permit(&state.keyframe_notify).await);

    assert!(!handle_client_keyframe_request(
        &mut cooldown,
        &mut refresh,
        &state,
        8,
        next_session + Duration::from_millis(40),
    ));
    assert!(!refresh.observe(8, next_session + Duration::from_millis(499), true, false));
}

#[tokio::test]
async fn set_local_cursor_notifies_supervisor_only_when_session_matches() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.session_id.store(7, Ordering::Release);
    state.set_capture_backend(Some(CaptureBackend::Dxgi));
    assert!(state.enable_cursor_capability(7));
    assert!(state.separate_cursor_flag.load(Ordering::Acquire));

    assert!(!apply_local_cursor(&state, 6, true));
    assert!(!state.local_cursor_enabled.load(Ordering::Acquire));
    assert!(state.separate_cursor_flag.load(Ordering::Acquire));
    assert!(!take_notify_permit(&state.keyframe_notify).await);

    assert!(apply_local_cursor(&state, 7, true));
    assert!(state.local_cursor_enabled.load(Ordering::Acquire));
    assert!(!state.separate_cursor_flag.load(Ordering::Acquire));
    assert!(take_notify_permit(&state.keyframe_notify).await);

    assert!(apply_local_cursor(&state, 7, false));
    assert!(!state.local_cursor_enabled.load(Ordering::Acquire));
    assert!(state.separate_cursor_flag.load(Ordering::Acquire));
    assert!(take_notify_permit(&state.keyframe_notify).await);

    assert!(apply_local_cursor(&state, 7, false));
    assert!(!state.local_cursor_enabled.load(Ordering::Acquire));
    assert!(state.separate_cursor_flag.load(Ordering::Acquire));
    assert!(take_notify_permit(&state.keyframe_notify).await);
}

#[test]
fn bandwidth_step_and_intermittent_loss_do_not_repeat_automatic_idr() {
    let start = Instant::now();
    let mut gate = AutomaticRefresh::default();
    let mut cc = CongestionController::new(CongestionConfig {
        initial_bitrate_kbps: 15_000,
        max_bitrate_kbps: 15_000,
        ..Default::default()
    });
    let mut requests = Vec::new();
    let mut rates = Vec::new();
    for i in 0..50 {
        let now = start + Duration::from_secs(i);
        let poor = (4..12).contains(&i) || (12..22).contains(&i) && i % 2 == 0 || i == 49;
        let rtt = if poor { 60_000 } else { 10_000 };
        let loss = if poor { 0.08 } else { 0.0 };
        let rate = cc.update_feedback_with_packet_stats_at(rtt, loss, 0, 1000, now);
        rates.push(rate);
        if gate.observe(7, now, cc.take_keyframe_request(), !poor) {
            requests.push(i);
        }
    }
    assert_eq!(requests, [4, 49]);
    assert!(rates[3..12].windows(2).all(|p| p[1] <= p[0]));
    assert!(rates[48] > rates[11] && rates[48] <= 15_000);
    assert!(gate.observe(8, start + Duration::from_secs(50), true, false));
    gate.requested(9, start);
    assert!(!gate.observe(9, start + Duration::from_secs(1), true, false));
}

pub(super) struct NackRequest {
    pub(super) queued: Instant,
    pub(super) session_id: u64,
    pub(super) frame_id: u32,
    pub(super) missing_indices: Vec<u16>,
    pub(super) target_addr: SocketAddr,
}
#[cfg(test)]
fn accept_input(last: &mut Option<(u64, u32)>, session: u64, packet: &InputPacket) -> bool {
    if session == 0
        || packet.session_id != session
        || last.is_some_and(|(sid, seq)| {
            sid == session && !core_transport::is_newer_frame(packet.sequence, seq)
        })
    {
        return false;
    }
    *last = Some((session, packet.sequence));
    true
}

fn release_expired_input(state: &ServerState, now: Instant, release: impl FnOnce()) {
    let _guard = state.session_lifecycle_lock.lock();
    let mut last = state.last_held_input.lock();
    if last.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(2)) {
        *last = None;
        drop(last);
        release();
    }
}

#[test]
fn idle_release_is_atomic_and_rearms_between_watchdog_ticks() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let at = Instant::now();
    for offset in [0, 5] {
        let start = at + Duration::from_secs(offset);
        *state.last_held_input.lock() = Some(start);
        release_expired_input(&state, at, || panic!("released fresh input"));
        let mut released = false;
        release_expired_input(&state, start + Duration::from_secs(3), || {
            assert!(state.session_lifecycle_lock.try_lock().is_none());
            released = true;
        });
        assert!(released);
        release_expired_input(&state, start + Duration::from_secs(4), || {
            panic!("duplicate release")
        });
    }
}

#[test]
fn input_snapshots_survive_loss_reordering_and_pings() {
    use core_protocol::{ButtonState, HeldInput, InputEvent as Event, MouseButton};
    let mut last = None;
    let mut held = HeldInput::default();
    let mut pressed = HeldInput::default();
    let key = Event::keyboard(29, true, false);
    let button = Event::MouseButton {
        button: MouseButton::Left,
        state: ButtonState::Pressed,
    };
    pressed.apply(&key);
    pressed.apply(&button);
    let mut receive = |sid, seq, event, expected: &HeldInput| {
        let pkt = InputPacket::new(sid, seq, event);
        let mut buf = [0; 96];
        let n = pkt.write_to_slice(&mut buf).unwrap();
        let pkt = InputPacket::from_packet(&buf[..n]).unwrap();
        if accept_input(&mut last, sid, &pkt) {
            if let Event::Snapshot(desired) = &pkt.event {
                held.clone().changes(desired, |event| held.apply(&event));
            } else {
                held.apply(&pkt.event);
            }
        }
        assert_eq!(&held, expected);
    };
    receive(1, 9, key, &{
        let mut h = HeldInput::default();
        h.apply(&Event::keyboard(29, true, false));
        h
    });
    receive(1, 10, button, &pressed);
    receive(1, 12, Event::MouseMoveRelative { dx: 1, dy: 2 }, &pressed);
    receive(1, 11, Event::keyboard(29, false, false), &pressed);
    let empty = HeldInput::default();
    receive(1, 14, Event::Snapshot(empty.clone()), &empty);
    receive(1, 16, Event::Snapshot(pressed.clone()), &pressed);
    receive(1, 15, Event::Snapshot(empty.clone()), &pressed);
    let state = RemoteWardHost::new(HostConfig::default()).state();
    for seq in 17..47 {
        *state.last_client_activity.lock() = Instant::now();
        receive(1, seq, Event::Snapshot(pressed.clone()), &pressed);
    }
    receive(2, 1, Event::Snapshot(empty.clone()), &empty);
}

#[derive(Default)]
struct MicCommand {
    session: u64,
    generation: u64,
    enabled: bool,
}

impl MicCommand {
    fn accept(&mut self, session: u64, generation: u64, enabled: bool) -> bool {
        if generation == 0
            || (self.session == session
                && (self.generation > generation
                    || (self.generation == generation && self.enabled != enabled)))
        {
            return false;
        }
        *self = Self {
            session,
            generation,
            enabled,
        };
        true
    }
}

#[test]
fn old_mic_disable_cannot_close_reenabled_device() {
    let mut command = MicCommand::default();
    assert!(command.accept(7, 1, true));
    assert!(command.accept(7, 2, false));
    assert!(command.accept(7, 3, true));
    assert!(!command.accept(7, 2, false));
    assert!(!command.accept(7, 3, false));
    assert!(command.enabled);
    assert!(command.accept(7, 3, true));
    assert!(command.accept(8, 1, false));
}

impl RemoteWardHost {
    pub(super) fn start_control(
        &self,
        control_socket: &Arc<core_transport::secure::Control>,
        video: &Arc<Mutex<Pipeline>>,
        paced_sender: &Arc<PacedSender<core_transport::secure::Media>>,
        nack_tx: tokio::sync::mpsc::Sender<NackRequest>,
        stun_tx_id: [u8; 12],
        video_port: u16,
    ) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
        let use_stun = self.config.stun;
        let control_video = Arc::clone(video);
        let (input_tx, input_worker) =
            input::InputWorker::spawn(Arc::clone(&self.state), Arc::clone(&self.input_injector));
        let input_tx_wd = input_tx.clone();

        // Фоновая задача обработки управляющих сообщений и ввода
        let control_task = {
            let socket = Arc::clone(control_socket);
            let state = Arc::clone(&self.state);
            let injector = Arc::clone(&self.input_injector);
            let paced_sender_ctrl = Arc::clone(paced_sender);
            let nack_tx_ctrl = nack_tx;
            let config_fps = self.config.fps;
            let share = self.config.clipboard;
            let files = self.config.clipboard_files;
            let allow_transfer = self.config.file_transfer;
            let mut transfer: Option<crate::transfer::Endpoint> = None;
            let mut caps = None;
            let slow = Arc::new(AtomicBool::new(false));
            let mut clip = None;
            let mut clip_sid = 0;
            let mic_opening = Arc::new(AtomicU64::new(0));
            let mut mic_command = MicCommand::default();
            let mut automatic_refresh = AutomaticRefresh::default();
            let mut client_keyframe_cooldown = ClientKeyframeCooldown::default();
            let mode = feedback::Mode::configured();
            let mut feedback = feedback::Feedback::new(mode);
            let expected_token = self.config.auth_token;
            tokio::spawn(async move {
                let mut buf = [0u8; CONTROL_WIRE_BUF];
                let mut plain = [0u8; CONTROL_PLAIN_BUF];
                let mut probe = tokio::task::JoinSet::new();
                let mut next_probe = Instant::now();
                let mut input_tracker = input::InputTracker::default();
                let mut observed_sid = state.session_id.load(Ordering::Acquire);
                let mut last_probe = (0, 0);
                let mut next_resize = Instant::now();
                let mut setup = tokio::task::JoinSet::new();
                let mut resize_task = tokio::task::JoinSet::new();
                let mut switch_monitor = tokio::task::JoinSet::new();
                let switch_seq = Arc::new(AtomicU64::new(0));
                let mut exchange = encoder_setup::Exchange::default();
                let openings = Arc::new(tokio::sync::Semaphore::new(2));
                let mut pending = None;
                let mut report_after_setup = None;
                let mut desired = None;
                let revision = Arc::new(AtomicU64::new(0));
                let mut next_hud = Instant::now();
                let mut hud = tokio::task::JoinSet::new();
                let mut err_limiter = RecvErrorLimiter::default();
                let idle_tick = tokio::time::sleep(Duration::from_millis(250));
                tokio::pin!(idle_tick);
                while state.is_running.load(Ordering::Relaxed) {
                    let current_sid = state.session_id.load(Ordering::Acquire);
                    if current_sid != observed_sid {
                        observed_sid = current_sid;
                        slow.store(false, Ordering::Relaxed);
                        automatic_refresh = AutomaticRefresh::default();
                        client_keyframe_cooldown = ClientKeyframeCooldown::default();
                        report_after_setup = None;
                        desired = None;
                        pending = None;
                        last_probe = (0, 0);
                        input_tracker.reset();
                        revision.fetch_add(1, Ordering::AcqRel);
                        resize_task.abort_all();
                        if current_sid != 0 {
                            probe.abort_all();
                        }
                        if mic_command.session != current_sid {
                            mic_opening.store(0, Ordering::Release);
                        }
                    }
                    if caps.is_some_and(|(sid, _)| sid != current_sid) {
                        caps = None;
                        transfer = None;
                        *state.transfer.lock() = None;
                    }
                    if clip.is_some() && current_sid != clip_sid {
                        clip = None;
                        clip_sid = 0;
                    }
                    if resize_task.is_empty() && Instant::now() >= next_resize {
                        if let Some((sid, size, version)) = pending
                            .take()
                            .filter(|(_, size, _)| *size != *state.stream_size.read())
                        {
                            let peer = state.clone();
                            let video = control_video.clone();
                            let revision = revision.clone();
                            next_resize = Instant::now() + Duration::from_secs(3);
                            resize_task.spawn_blocking(move || {
                                resize(&peer, &video, sid, size, &revision, version, mode)
                            });
                        }
                    }
                    let recv_res = tokio::select! {
                        result = setup.join_next(), if !setup.is_empty() => {
                            if let Some(Err(error)) = result {
                                tracing::warn!(%error, "encoder setup failed");
                            }
                            continue;
                        }
                        result = resize_task.join_next(), if !resize_task.is_empty() => {
                            if let Some(Err(error)) = result {
                                if !error.is_cancelled() {
                                    tracing::warn!(%error, "stream resize failed");
                                }
                            }
                            if let Some((sid, sequence, src)) = report_after_setup.take() {
                                stream_report(&socket, &state, &mic_command, sid, sequence, src).await;
                            }
                            continue;
                        }
                        result = switch_monitor.join_next(), if !switch_monitor.is_empty() => {
                            if let Some(Err(error)) = result {
                                tracing::warn!(%error, "monitor switch failed");
                            }
                            continue;
                        }
                        res = socket.raw.recv_from(&mut buf) => res,
                        _ = &mut idle_tick => {
                            idle_tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(250));
                            continue;
                        }
                    };
                    match recv_res {
                        Ok((len, src)) => {
                            err_limiter.on_ok();
                            if !state.is_running.load(Ordering::Acquire) {
                                break;
                            }
                            let data = &buf[..len];
                            if data.is_empty() {
                                continue;
                            }

                            // 0. Если STUN-ответ ещё не получен, проверяем STUN Binding Response
                            if use_stun && state.public_endpoint.read().is_none() {
                                if let Ok(public_addr) =
                                    core_transport::parse_binding_response(data, &stun_tx_id)
                                {
                                    *state.public_endpoint.write() = Some(public_addr);
                                    tracing::info!(
                                        "============================================================"
                                    );
                                    tracing::info!(
                                        "   ПУБЛИЧНЫЙ АДРЕС ХОСТА ДЛЯ ПОДКЛЮЧЕНИЯ ИЗ ИНТЕРНЕТА (WAN):  "
                                    );
                                    tracing::info!(
                                        "   -> {}                                          ",
                                        public_addr
                                    );
                                    tracing::info!(
                                        "============================================================"
                                    );
                                    continue;
                                }
                            }

                            let Some((n, control_sequence)) = socket
                                .incoming_with_sequence(src, expected_token, data, &mut plain)
                                .await
                            else {
                                continue;
                            };
                            let data = &plain[..n];
                            // 1. Проверяем пакеты ввода (MSG_TYPE_INPUT)
                            // Пакеты ввода поступают по управляющему сокету клиента: проверяем точный SocketAddr,
                            // активный session_id != 0 и совпадение session_id пакета ДО обновления last_client_activity.
                            if data[0] == core_protocol::MSG_TYPE_INPUT {
                                let is_authorized_endpoint = {
                                    let ctrl = state.client_control_endpoint.read();
                                    is_exact_endpoint(*ctrl, src)
                                };

                                if is_authorized_endpoint {
                                    let active_sid = state.session_id.load(Ordering::SeqCst);
                                    if active_sid != 0 {
                                        if let Ok(mut input_pkt) = InputPacket::from_packet(data) {
                                            if input_pkt.session_id == active_sid {
                                                let _guard = state.session_lifecycle_lock.lock();
                                                if state.session_id.load(Ordering::Acquire)
                                                    != active_sid
                                                {
                                                    continue;
                                                }
                                                if !state.capture_primed.load(Ordering::Acquire) {
                                                    continue;
                                                }
                                                if transfer.as_ref().is_some_and(|t| {
                                                    t.handle.dialog.load(Ordering::Acquire)
                                                }) {
                                                    if state.last_held_input.lock().take().is_some()
                                                    {
                                                        input_tx.enqueue_release();
                                                    }
                                                    continue;
                                                }
                                                if !input_tracker.accept(active_sid, &input_pkt) {
                                                    continue;
                                                }
                                                *state.last_client_activity.lock() = Instant::now();
                                                if let core_protocol::InputEvent::MouseMoveAbsolute { x, y } = &mut input_pkt.event {
                                                    let size = *state.stream_size.read();
                                                    if size != StreamSize::Native {
                                                        let (_, _, w, h) = injector.region_snapshot();
                                                        let (cw, ch) = size.fit((w, h));
                                                        *x = source_pixel(*x, cw, w);
                                                        *y = source_pixel(*y, ch, h);
                                                    }
                                                }
                                                if matches!(
                                                    input_pkt.event,
                                                    core_protocol::InputEvent::Snapshot(_)
                                                        | core_protocol::InputEvent::Keyboard { .. }
                                                        | core_protocol::InputEvent::MouseButton { .. }
                                                ) {
                                                    *state.last_held_input.lock() =
                                                        Some(Instant::now());
                                                }
                                                let _ = input_tx
                                                    .enqueue_event(active_sid, input_pkt.event);
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            // 2. Проверяем управляющие сообщения (MSG_TYPE_CONTROL)
                            if let Ok(ctrl_msg) = ControlMessage::from_packet(data) {
                                if let Err(reason) =
                                    validate_incoming_control(&ctrl_msg, config_fps)
                                {
                                    tracing::debug!(
                                        reason,
                                        "Отклонён некорректный управляющий пакет"
                                    );
                                    continue;
                                }
                                let active_sid = state.session_id.load(Ordering::SeqCst);
                                let is_known_client = {
                                    let ctrl = state.client_control_endpoint.read();
                                    is_exact_endpoint(*ctrl, src)
                                };
                                let is_authorized_session = is_known_client
                                    && active_sid != 0
                                    && ctrl_msg.session_id() == Some(active_sid);

                                // Обновляем last_client_activity СТРОГО после парсинга, валидации и проверки session_id == active_sid
                                if is_authorized_session {
                                    *state.last_client_activity.lock() = Instant::now();
                                }

                                let initial_limits = match &ctrl_msg {
                                    ControlMessage::ClientHelloWithSize {
                                        video_kbps,
                                        size,
                                        ..
                                    } => (Some(*video_kbps), *size),
                                    ControlMessage::ClientHelloWithRate { video_kbps, .. } => {
                                        (Some(*video_kbps), StreamSize::Native)
                                    }
                                    _ => (None, StreamSize::Native),
                                };
                                match ctrl_msg {
                                    ControlMessage::BandwidthTest { step } => {
                                        while probe.try_join_next().is_some() {}
                                        if active_sid == 0
                                            && setup.is_empty()
                                            && probe.is_empty()
                                            && Instant::now() >= next_probe
                                        {
                                            next_probe =
                                                Instant::now() + Duration::from_millis(320);
                                            probe.spawn(core_transport::bandwidth::send_step(
                                                socket.clone(),
                                                src,
                                                step,
                                            ));
                                        }
                                    }
                                    ControlMessage::ClientHello(hello)
                                    | ControlMessage::ClientHelloWithSize { hello, .. }
                                    | ControlMessage::ClientHelloWithRate { hello, .. } => {
                                        if expected_token == 0
                                            || !constant_time_eq_u64(
                                                hello.client_token,
                                                expected_token,
                                            )
                                        {
                                            continue;
                                        }
                                        if hello.protocol_version != u32::from(PROTOCOL_VERSION) {
                                            let rejection = ControlMessage::Disconnect {
                                                session_id: 0,
                                                reason: "incompatible_protocol".into(),
                                            };
                                            if let Ok(bytes) = rejection.to_packet() {
                                                let _ = socket.send_to(&bytes, src).await;
                                            }
                                            continue;
                                        }
                                        if !setup.is_empty()
                                            || (active_sid != 0
                                                && !is_known_client
                                                && state.last_client_activity.lock().elapsed()
                                                    <= SESSION_TAKEOVER_TIMEOUT)
                                        {
                                            continue;
                                        }
                                        let Some(deadline) = exchange.deadline(
                                            src,
                                            &hello,
                                            active_sid,
                                            initial_limits,
                                            Instant::now(),
                                        ) else {
                                            continue;
                                        };
                                        let Ok(permit) = openings.clone().try_acquire_owned()
                                        else {
                                            continue;
                                        };
                                        revision.fetch_add(1, Ordering::AcqRel);
                                        pending = None;
                                        desired = None;
                                        report_after_setup = None;
                                        resize_task.abort_all();
                                        probe.abort_all();
                                        let state = state.clone();
                                        let control_video = control_video.clone();
                                        let socket = socket.clone();
                                        let paced_sender_ctrl = paced_sender_ctrl.clone();
                                        let input_tx_setup = input_tx.clone();
                                        setup.spawn(async move {
                                            let session_state = Arc::clone(&state);
                                            let slot = Arc::clone(&control_video);
                                            let request = hello.clone();
                                            let negotiated_fps =
                                                negotiate_client_fps(hello.target_fps, config_fps);
                                            let prepared = encoder_setup::run(deadline, permit, move |pending| {
                                                let plan = encoder_setup::with_capture(pending, || prepare_session(
                                                    &session_state,
                                                    &slot,
                                                    &request,
                                                    src,
                                                    (expected_token, active_sid, pending),
                                                    negotiated_fps,
                                                    initial_limits,
                                                ))?;
                                                let monitor = session_state.target_monitor_index.load(Ordering::Acquire);
                                                let region = ScreenCaptureSession::monitor_region(monitor as usize);
                                                Ok::<_, &'static str>((plan, monitor, region))
                                            })
                                            .await;
                                            let (mut plan, monitor, region) = match prepared {
                                                Ok(Ok(plan)) => plan,
                                                Ok(Err(reason)) => {
                                                    tracing::warn!(stage = "host_handshake", reason,
                                                        offered = ?hello.supported_codecs, preferred = ?hello.preferred_codec,
                                                        width = hello.screen_width, height = hello.screen_height,
                                                        fps = negotiated_fps, "ClientHello rejected");
                                                    if reason == "no common encoder" {
                                                        let rejection = ControlMessage::Disconnect {
                                                            session_id: 0,
                                                            reason: "no_common_codec".into(),
                                                        };
                                                        if let Ok(bytes) = rejection.to_packet() {
                                                            let _ = socket.send_to(&bytes, src).await;
                                                        }
                                                    }
                                                    return;
                                                }
                                                Err(err) => {
                                                    tracing::error!(%err, "encoder setup failed");
                                                    return;
                                                }
                                            };

                                            let new_sid = plan.sid;
                                            let selected = plan.codec;
                                            let (real_w, real_h) = plan.dimensions;
                                            let is_local_lan = is_local_lan_ip(src.ip());

                                            let client_refresh_rate = hello.display_refresh_rate;

                                            let strategy = if is_local_lan {
                                                if negotiated_fps >= 90 || client_refresh_rate >= 90 {
                                                    core_protocol::StreamingStrategy::UltraLan
                                                } else {
                                                    core_protocol::StreamingStrategy::StandardWifi
                                                }
                                            } else {
                                                core_protocol::StreamingStrategy::WanRemote
                                            };

                                            let response = ControlMessage::ServerHello(ServerHello {
                                                server_name: "remote-ward-host".into(),
                                                server_version: "0.1.0".into(),
                                                protocol_version: PROTOCOL_VERSION as u32,
                                                session_id: new_sid,
                                                selected_codec: selected,
                                                strategy,
                                                width: real_w,
                                                height: real_h,
                                                target_fps: negotiated_fps,
                                                nack_enabled: hello.supports_nack,
                                                video_port,
                                            });

                                            let Ok(bytes) = response.to_packet() else { return };
                                            let result = plan.commit(&state, &control_video, deadline, || {
                                                if state.target_monitor_index.load(Ordering::Acquire) != monitor {
                                                    return Err(std::io::ErrorKind::ConnectionAborted.into());
                                                }
                                                socket.try_accept_session(src, new_sid, &bytes, deadline)
                                            }, |replacement| {
                                                if replacement {
                                                    input_tx_setup.enqueue_release();
                                                }
                                                let (x, y, w, h) = region.unwrap_or_else(|| (0, 0,
                                                    state.display_width.load(Ordering::Relaxed),
                                                    state.display_height.load(Ordering::Relaxed),
                                                ));
                                                input_tx_setup.enqueue_region(new_sid, (x, y, w, h));
                                                paced_sender_ctrl.set_target_fps(negotiated_fps);
                                                socket.set_outbound_rate(state.target_bitrate_kbps.load(Ordering::Acquire));
                                            }).await;
                                            match result {
                                                Ok(()) => tracing::info!(?selected, ?strategy, negotiated_fps, real_w, real_h, "session established"),
                                                Err(error) => tracing::warn!(%error, "session activation cancelled"),
                                            }
                                        });
                                    }

                                    ControlMessage::RequestKeyframe { reason, .. }
                                        if is_authorized_session =>
                                    {
                                        if handle_client_keyframe_request(
                                            &mut client_keyframe_cooldown,
                                            &mut automatic_refresh,
                                            &state,
                                            active_sid,
                                            Instant::now(),
                                        ) {
                                            tracing::debug!(
                                                "Клиент запросил ключевой кадр: {}",
                                                reason
                                            );
                                        } else {
                                            tracing::trace!(
                                                "Пропуск повторного запроса ключевого кадра (cooldown): {}",
                                                reason
                                            );
                                        }
                                    }

                                    ControlMessage::Nack {
                                        frame_id,
                                        missing_packet_indices,
                                        ..
                                    } if is_authorized_session => {
                                        if let Some(target) = *state.client_endpoint.read() {
                                            if let Err(
                                                tokio::sync::mpsc::error::TrySendError::Full(_),
                                            ) = nack_tx_ctrl.try_send(NackRequest {
                                                queued: Instant::now(),
                                                session_id: active_sid,
                                                frame_id,
                                                missing_indices: missing_packet_indices,
                                                target_addr: target,
                                            }) {
                                                tracing::trace!(
                                                    "[NACK] Очередь ретрансмитов заполнена, пропуск NACK для кадра #{}",
                                                    frame_id
                                                );
                                            }
                                        }
                                    }

                                    ControlMessage::Capabilities {
                                        bits, reply: false, ..
                                    } if is_authorized_session => {
                                        if caps.is_some_and(|(sid, _)| sid != active_sid) {
                                            transfer = None;
                                            *state.transfer.lock() = None;
                                            caps = None;
                                        }
                                        let dxgi_usable =
                                            state.capture_backend_dxgi.load(Ordering::Acquire)
                                                && !state
                                                    .cursor_stream
                                                    .lock()
                                                    .is_fallback_baked(active_sid);
                                        let mut started = None;
                                        let (mut agreed, started_transfer, enabled_cursor) =
                                            negotiate_session_caps(
                                                caps,
                                                active_sid,
                                                bits,
                                                allow_transfer,
                                                dxgi_usable,
                                                || {
                                                    let owner = state.clone();
                                                    let budget = state.clone();
                                                    let congested = slow.clone();
                                                    match crate::transfer::Endpoint::start(
                                                        socket.clone(),
                                                        src,
                                                        active_sid,
                                                        true,
                                                        move || {
                                                            owner.is_running.load(Ordering::Acquire)
                                                                && owner
                                                                    .session_id
                                                                    .load(Ordering::Acquire)
                                                                    == active_sid
                                                        },
                                                        move || {
                                                            let rate =
                                                                supervisor::media_budget(&budget);
                                                            let slow =
                                                                congested.load(Ordering::Relaxed);
                                                            (
                                                                if slow { rate / 2 } else { rate },
                                                                false,
                                                            )
                                                        },
                                                    ) {
                                                        Ok(endpoint) => {
                                                            started = Some(endpoint);
                                                            true
                                                        }
                                                        Err(_) => false,
                                                    }
                                                },
                                            );
                                        if started_transfer {
                                            transfer = started;
                                            *state.transfer.lock() =
                                                transfer.as_ref().map(|t| t.handle.clone());
                                        }
                                        if enabled_cursor
                                            && !state.enable_cursor_capability(active_sid)
                                        {
                                            agreed &= !CAP_CURSOR;
                                        }
                                        caps = Some((active_sid, agreed));
                                        let reply = ControlMessage::Capabilities {
                                            session_id: active_sid,
                                            bits: agreed,
                                            reply: true,
                                        };
                                        if let Ok(bytes) = reply.to_packet() {
                                            let _ =
                                                socket.send_session(active_sid, &bytes, src).await;
                                        }
                                    }
                                    ControlMessage::Transfer { id, packet, .. }
                                        if is_authorized_session =>
                                    {
                                        if let Some(peer) = &transfer {
                                            peer.receive(active_sid, id, packet);
                                        }
                                    }
                                    ControlMessage::ClipboardSync { packet, .. }
                                        if share && is_authorized_session =>
                                    {
                                        if clip_sid != active_sid {
                                            if !matches!(
                                                packet,
                                                core_protocol::ClipboardPacket::Hello { .. }
                                            ) {
                                                continue;
                                            }
                                            clip_sid = active_sid;
                                            let owner = state.clone();
                                            let congested = slow.clone();
                                            let outbound = socket.clone();
                                            let budget = state.clone();
                                            clip = Some(crate::clipboard::SharedExchange::start(
                                                socket.clone(),
                                                src,
                                                active_sid,
                                                files,
                                                move || {
                                                    owner.is_running.load(Ordering::Acquire)
                                                        && owner.session_id.load(Ordering::Acquire)
                                                            == active_sid
                                                },
                                                move |sending| {
                                                    let slow = congested.load(Ordering::Relaxed)
                                                        || outbound.outbound_delay()
                                                            >= Duration::from_millis(30);
                                                    let rate = crate::clipboard::transfer_kbps(
                                                        supervisor::media_budget(&budget),
                                                        slow,
                                                    );
                                                    let mut slot = budget.clipboard_rate.lock();
                                                    if budget.session_id.load(Ordering::Acquire)
                                                        == active_sid
                                                    {
                                                        *slot = (
                                                            active_sid,
                                                            if sending { rate } else { 0 },
                                                        );
                                                    }
                                                    (rate, slow)
                                                },
                                            ));
                                        }
                                        if let Some(exchange) = &clip {
                                            exchange.receive(packet);
                                        }
                                    }
                                    ControlMessage::Ping {
                                        session_id: ping_sid,
                                        sequence,
                                        send_timestamp_us,
                                    } => {
                                        if let Some(pong) = active_pong(
                                            &state,
                                            src,
                                            ping_sid,
                                            sequence,
                                            send_timestamp_us,
                                        ) {
                                            if let Ok(pong_bytes) = pong.to_packet() {
                                                let _ = socket
                                                    .send_session(ping_sid, &pong_bytes, src)
                                                    .await;
                                            }
                                        }
                                    }

                                    ControlMessage::ChangeStreamSettings {
                                        target_bitrate_kbps,
                                        target_fps,
                                        ..
                                    } if is_authorized_session => {
                                        let clamped = target_bitrate_kbps.clamp(
                                            core_protocol::MIN_VIDEO_KBPS,
                                            core_protocol::MAX_VIDEO_KBPS,
                                        );
                                        let clamped_fps = clamp_target_fps(target_fps);
                                        let (old, old_fps) = {
                                            let _guard = state.session_lifecycle_lock.lock();
                                            if state.session_id.load(Ordering::Acquire)
                                                != active_sid
                                            {
                                                continue;
                                            }
                                            let mut cc = state.congestion.write();
                                            let old = cc.bitrate_ceiling();
                                            cc.set_bitrate_ceiling(clamped);
                                            let rate = cc.current_bitrate_kbps();
                                            state.target_bitrate_kbps.store(rate, Ordering::SeqCst);
                                            let old_fps = state
                                                .target_fps
                                                .swap(clamped_fps, Ordering::SeqCst);
                                            paced_sender_ctrl.set_target_fps(clamped_fps);
                                            socket.set_outbound_rate(rate);
                                            feedback.settings(active_sid, control_sequence);
                                            (old, old_fps)
                                        };
                                        tracing::info!(
                                            "[СЕТЬ] Клиент запросил изменение параметров: битрейт {} -> {} кбит/с, FPS {} -> {}",
                                            old, clamped, old_fps, clamped_fps
                                        );
                                    }

                                    ControlMessage::HudProbe { screens, .. }
                                        if is_authorized_session && Instant::now() >= next_hud =>
                                    {
                                        while hud.try_join_next().is_some() {}
                                        if !hud.is_empty() {
                                            continue;
                                        }
                                        next_hud = Instant::now() + Duration::from_millis(500);
                                        let state = state.clone();
                                        let socket = socket.clone();
                                        hud.spawn(async move {
                                            let monitors = if screens {
                                                tokio::task::spawn_blocking(
                                                    ScreenCaptureSession::enumerate_monitors,
                                                )
                                                .await
                                                .ok()
                                                .and_then(Result::ok)
                                                .map(|v| {
                                                    v.into_iter()
                                                        .take(32)
                                                        .map(|(_, w, h)| (w, h))
                                                        .collect()
                                                })
                                            } else {
                                                None
                                            };
                                            if state.session_id.load(Ordering::Acquire)
                                                != active_sid
                                            {
                                                return;
                                            }
                                            let report = ControlMessage::HudReport {
                                                session_id: active_sid,
                                                monitors,
                                                selected: state
                                                    .target_monitor_index
                                                    .load(Ordering::Acquire),
                                                restore_failed: state
                                                    .restore_failed
                                                    .load(Ordering::Acquire),
                                                privacy: state
                                                    .privacy_display_enabled
                                                    .load(Ordering::Acquire),
                                                video_kbps: super::supervisor::video_budget(&state),
                                                fps: state.target_fps.load(Ordering::Relaxed),
                                                cable: {
                                                    let mic = state.virtual_mic.lock();
                                                    mic.as_ref().filter(|mic| mic.ready()).map(
                                                        |mic| {
                                                            mic.device_name()
                                                                .chars()
                                                                .take(128)
                                                                .collect()
                                                        },
                                                    )
                                                },
                                            };
                                            if let Ok(bytes) = report.to_packet() {
                                                let _ = socket
                                                    .send_session(active_sid, &bytes, src)
                                                    .await;
                                            }
                                        });
                                    }
                                    ControlMessage::StreamProbe {
                                        sequence, limit, ..
                                    } if is_authorized_session => {
                                        if last_probe.0 != active_sid {
                                            last_probe = (active_sid, 0);
                                            desired = None;
                                            next_resize = Instant::now();
                                        }
                                        if sequence <= last_probe.1 {
                                            continue;
                                        }
                                        last_probe.1 = sequence;
                                        if let Some(size) = limit {
                                            if desired != Some(size) {
                                                revision.fetch_add(1, Ordering::AcqRel);
                                                desired = Some(size);
                                            }
                                            let version = revision.load(Ordering::Acquire);
                                            pending = (*state.stream_size.read() != size)
                                                .then_some((active_sid, size, version));
                                        }
                                        if state.session_id.load(Ordering::Acquire) != active_sid {
                                            continue;
                                        }
                                        if pending.is_some()
                                            && resize_task.is_empty()
                                            && Instant::now() >= next_resize
                                        {
                                            report_after_setup = Some((active_sid, sequence, src));
                                        } else {
                                            stream_report(
                                                &socket,
                                                &state,
                                                &mic_command,
                                                active_sid,
                                                sequence,
                                                src,
                                            )
                                            .await;
                                        }
                                    }
                                    ControlMessage::ClientStats { .. } if is_authorized_session => {
                                        let Some(mut report) =
                                            feedback.accept(&ctrl_msg, control_sequence)
                                        else {
                                            continue;
                                        };
                                        let now = Instant::now();
                                        let guard = state.session_lifecycle_lock.lock();
                                        if state.session_id.load(Ordering::Acquire) != active_sid {
                                            continue;
                                        }
                                        let sent_packets = state
                                            .video_packets_sent_window
                                            .swap(0, Ordering::Relaxed);
                                        report.sent = sent_packets;
                                        let audio_sent = state
                                            .audio_packets_sent_window
                                            .swap(0, Ordering::Relaxed);
                                        let audio_errors = state
                                            .audio_send_errors_window
                                            .swap(0, Ordering::Relaxed);
                                        let (new_bitrate, want_keyframe, signal, shadow_rate) = {
                                            let mut cc = state.congestion.write();
                                            let (signal, shadow) =
                                                feedback.update(&mut cc, report, now);
                                            (
                                                cc.current_bitrate_kbps(),
                                                cc.take_keyframe_request(),
                                                signal,
                                                shadow,
                                            )
                                        };
                                        slow.store(
                                            signal != DelaySignal::Normal
                                                || report.rtt_us > 80_000
                                                || report.loss > 0.01
                                                || report.repaired > 2,
                                            Ordering::Relaxed,
                                        );
                                        let traffic = socket.set_outbound_rate(new_bitrate);
                                        tracing::debug!(
                                            ?traffic,
                                            ?mode,
                                            ?signal,
                                            ?shadow_rate,
                                            sent_packets,
                                            audio_sent,
                                            audio_errors,
                                            rtt_us = report.rtt_us,
                                            jitter_us = report.jitter_us,
                                            packet_loss_rate = report.loss,
                                            repaired = report.repaired,
                                            new_bitrate,
                                            want_keyframe,
                                            "media send"
                                        );
                                        state
                                            .target_bitrate_kbps
                                            .store(new_bitrate, Ordering::SeqCst);

                                        if automatic_refresh.observe(
                                            active_sid,
                                            now,
                                            want_keyframe,
                                            sent_packets >= 50
                                                && signal == DelaySignal::Normal
                                                && report.loss < 0.005
                                                && report.repaired <= 2,
                                        ) {
                                            state.force_keyframe.store(true, Ordering::SeqCst);
                                            state.keyframe_notify.notify_one();
                                        }
                                        drop(guard);
                                    }

                                    ControlMessage::SwitchMonitor { monitor_index, .. }
                                        if is_authorized_session =>
                                    {
                                        if state.privacy_display_enabled.load(Ordering::Acquire) {
                                            tracing::debug!(
                                                "Пропуск SwitchMonitor: активен приватный виртуальный дисплей"
                                            );
                                            continue;
                                        }
                                        let seq = switch_seq.fetch_add(1, Ordering::AcqRel) + 1;
                                        let state = state.clone();
                                        let switch_seq = switch_seq.clone();
                                        let input_tx_switch = input_tx.clone();
                                        switch_monitor.spawn(async move {
                                            let monitors = tokio::task::spawn_blocking(
                                                ScreenCaptureSession::enumerate_monitors,
                                            )
                                            .await
                                            .ok()
                                            .and_then(|res| res.ok())
                                            .unwrap_or_default();
                                            let count = if monitors.is_empty() {
                                                1
                                            } else {
                                                monitors.len() as u32
                                            };
                                            let actual_index = monitor_index % count;
                                            let updated = {
                                                let _guard = state.session_lifecycle_lock.lock();
                                                if !state.is_running.load(Ordering::Acquire)
                                                    || state.session_id.load(Ordering::Acquire)
                                                        != active_sid
                                                    || state
                                                        .privacy_display_enabled
                                                        .load(Ordering::Acquire)
                                                    || switch_seq.load(Ordering::Acquire) != seq
                                                {
                                                    false
                                                } else {
                                                    state
                                                        .target_monitor_index
                                                        .store(actual_index, Ordering::SeqCst);
                                                    state
                                                        .force_keyframe
                                                        .store(true, Ordering::SeqCst);
                                                    true
                                                }
                                            };
                                            if updated {
                                                input_tx_switch.enqueue_refresh();
                                                state.keyframe_notify.notify_one();
                                                tracing::info!(
                                                    "Клиент запросил переключение монитора: индекс {} (всего мониторов: {}) -> выбор: #{}",
                                                    monitor_index, count, actual_index
                                                );
                                            }
                                        });
                                    }

                                    ControlMessage::SetPrivacyDisplay {
                                        enabled,
                                        width,
                                        height,
                                        refresh_rate,
                                        ..
                                    } if is_authorized_session => {
                                        {
                                            let _guard = state.session_lifecycle_lock.lock();
                                            if state.session_id.load(Ordering::Acquire)
                                                != active_sid
                                            {
                                                continue;
                                            }
                                            *state.privacy_request.lock() =
                                                Some(PrivacyDisplayRequest {
                                                    session_id: active_sid,
                                                    enabled,
                                                    width,
                                                    height,
                                                    refresh_rate,
                                                });
                                        }
                                        tracing::info!(
                                            "Клиент запросил приватный виртуальный дисплей: enabled={}, {}x{}@{}Hz",
                                            enabled, width, height, refresh_rate
                                        );
                                        state.privacy_notify.notify_one();
                                    }

                                    ControlMessage::SetLocalCursor { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        if apply_local_cursor(&state, active_sid, enabled) {
                                            tracing::info!("Клиент установил локальный аппаратный курсор (0 мс задержки): {}", enabled);
                                        }
                                    }

                                    ControlMessage::SetHostAudioEnabled { enabled, .. }
                                        if is_authorized_session =>
                                    {
                                        {
                                            let _guard = state.session_lifecycle_lock.lock();
                                            if state.session_id.load(Ordering::Acquire)
                                                != active_sid
                                            {
                                                continue;
                                            }
                                            state
                                                .host_audio_enabled
                                                .store(enabled, Ordering::Release);
                                        }
                                        let ack = ControlMessage::HostAudioAck {
                                            session_id: active_sid,
                                            enabled,
                                        };
                                        if let Ok(bytes) = ack.to_packet() {
                                            let _ =
                                                socket.send_session(active_sid, &bytes, src).await;
                                        }
                                    }

                                    ControlMessage::SetMicEnabled {
                                        enabled,
                                        generation,
                                        ..
                                    } if is_authorized_session => {
                                        let mut dropped_mic = None;
                                        let start = {
                                            let _guard = state.session_lifecycle_lock.lock();
                                            if state.session_id.load(Ordering::Acquire)
                                                != active_sid
                                            {
                                                continue;
                                            }
                                            let duplicate = mic_command.session == active_sid
                                                && mic_command.generation == generation;
                                            if !mic_command.accept(active_sid, generation, enabled)
                                            {
                                                continue;
                                            }
                                            if !duplicate {
                                                mic_opening.store(0, Ordering::Release);
                                            }
                                            if !enabled {
                                                mic_opening.store(0, Ordering::Release);
                                                dropped_mic = state.virtual_mic.lock().take();
                                                if let Some(mic) = &dropped_mic {
                                                    mic.clear();
                                                }
                                                false
                                            } else if state.virtual_mic.lock().is_some() {
                                                false
                                            } else {
                                                if mic_opening.load(Ordering::Acquire) != 0 {
                                                    continue;
                                                }

                                                mic_opening.store(generation, Ordering::Release);
                                                true
                                            }
                                        };
                                        if let Some(old_mic) = dropped_mic {
                                            drop(tokio::task::spawn_blocking(move || {
                                                drop(old_mic)
                                            }));
                                        }
                                        let state = state.clone();
                                        let socket = socket.clone();
                                        let opening = mic_opening.clone();
                                        tokio::spawn(async move {
                                            let mut error = None;
                                            if start {
                                                let result = tokio::task::spawn_blocking(
                                                    crate::mic_output::VirtualMicPlayer::start,
                                                )
                                                .await;
                                                let (stale, previous_mic) = {
                                                    let _guard =
                                                        state.session_lifecycle_lock.lock();
                                                    if state.session_id.load(Ordering::Acquire)
                                                        != active_sid
                                                        || opening
                                                            .compare_exchange(
                                                                generation,
                                                                0,
                                                                Ordering::AcqRel,
                                                                Ordering::Acquire,
                                                            )
                                                            .is_err()
                                                    {
                                                        (true, result.ok().and_then(Result::ok))
                                                    } else {
                                                        match result {
                                                            Ok(Ok(player)) => (
                                                                false,
                                                                state
                                                                    .virtual_mic
                                                                    .lock()
                                                                    .replace(player),
                                                            ),
                                                            Ok(Err(err)) => {
                                                                error = Some(err);
                                                                (false, None)
                                                            }
                                                            Err(e) => {
                                                                error = Some(e.to_string());
                                                                (false, None)
                                                            }
                                                        }
                                                    }
                                                };
                                                if let Some(old_mic) = previous_mic {
                                                    old_mic.clear();
                                                    drop(tokio::task::spawn_blocking(move || {
                                                        drop(old_mic)
                                                    }));
                                                }
                                                if stale {
                                                    return;
                                                }
                                            }
                                            let ack = ControlMessage::MicStatusAck {
                                                generation,
                                                session_id: active_sid,
                                                enabled: enabled && error.is_none(),
                                                error,
                                            };
                                            if let Ok(bytes) = ack.to_packet() {
                                                let _ = socket
                                                    .send_session(active_sid, &bytes, src)
                                                    .await;
                                            }
                                        });
                                    }

                                    ControlMessage::Disconnect { reason, .. }
                                        if is_authorized_session =>
                                    {
                                        tracing::info!("Клиент отключился: {}", reason);
                                        if disconnect_client(
                                            &state,
                                            &socket,
                                            active_sid,
                                            &reason,
                                            || {
                                                input_tx.enqueue_release();
                                            },
                                        ) {
                                            slow.store(false, Ordering::Relaxed);
                                            revision.fetch_add(1, Ordering::AcqRel);
                                            pending = None;
                                            desired = None;
                                            report_after_setup = None;
                                            resize_task.abort_all();
                                            probe.abort_all();
                                            state.privacy_notify.notify_one();
                                        }
                                    }

                                    _ => {}
                                }
                            }
                        }
                        Err(e) => {
                            let (action, delay, suppressed) =
                                err_limiter.on_error(&e, Instant::now());
                            if let Some(count) = suppressed {
                                match action {
                                    RecvErrorAction::Stop => {
                                        tracing::error!(
                                            %e,
                                            suppressed = count,
                                            "Критический сбой control сокета, остановка цикла управления"
                                        );
                                        break;
                                    }
                                    RecvErrorAction::Backoff => {
                                        tracing::error!(
                                            %e,
                                            suppressed = count,
                                            "Ошибка чтения control сокета"
                                        );
                                    }
                                    RecvErrorAction::AuthDrop => {
                                        tracing::debug!(
                                            %e,
                                            suppressed = count,
                                            "Некорректная датаграмма на control сокете"
                                        );
                                    }
                                    RecvErrorAction::Continue => {}
                                }
                            }
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                        }
                    }
                }
                input_worker.shutdown().await;
            })
        };

        // Фоновый Watchdog активности клиента (Stuck Keys @ 2s, Session Expire @ HOST_SESSION_EXPIRE_MS)
        let watchdog_task = {
            let state_wd = Arc::clone(&self.state);
            let socket_wd = Arc::clone(control_socket);
            tokio::spawn(async move {
                const SESSION_EXPIRE_TIMEOUT: Duration =
                    Duration::from_millis(core_protocol::HOST_SESSION_EXPIRE_MS);
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                while state_wd.is_running.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let ctrl_addr = *state_wd.client_control_endpoint.read();
                    let has_client =
                        ctrl_addr.is_some() || state_wd.client_endpoint.read().is_some();
                    if has_client {
                        let idle = state_wd.last_client_activity.lock().elapsed();
                        release_expired_input(&state_wd, Instant::now(), || {
                            input_tx_wd.enqueue_release();
                        });
                        if idle > SESSION_EXPIRE_TIMEOUT {
                            let timed_out_sid = state_wd.session_id.load(Ordering::Acquire);
                            if retire_session(
                                &state_wd,
                                timed_out_sid,
                                Some(SESSION_EXPIRE_TIMEOUT),
                                || input_tx_wd.enqueue_release(),
                            ) {
                                tracing::warn!(
                                    "Таймаут сессии клиента (>{} мс без активности, sid={}). Сброс состояния клавиш и сессии.",
                                    SESSION_EXPIRE_TIMEOUT.as_millis(),
                                    timed_out_sid
                                );
                                if let Some(addr) = ctrl_addr {
                                    let disc = ControlMessage::Disconnect {
                                        session_id: timed_out_sid,
                                        reason: "session_timeout".into(),
                                    };
                                    if let Ok(pkt) = disc.to_packet() {
                                        let _ = tokio::time::timeout(
                                            Duration::from_millis(100),
                                            socket_wd.send_session(timed_out_sid, &pkt, addr),
                                        )
                                        .await;
                                    }
                                }
                                // Clear only the retired active peer; a concurrent reconnect may already live in `confirmed`.
                                {
                                    let _guard = state_wd.session_lifecycle_lock.lock();
                                    if state_wd.session_id.load(Ordering::Acquire) == 0 {
                                        socket_wd.clear_active();
                                    }
                                }
                                state_wd.privacy_notify.notify_one();
                            }
                        }
                    }
                }
            })
        };

        (control_task, watchdog_task)
    }
}

fn resize(
    state: &ServerState,
    video: &Mutex<Pipeline>,
    sid: u64,
    size: StreamSize,
    revision: &AtomicU64,
    version: u64,
    mode: feedback::Mode,
) {
    if state.session_id.load(Ordering::Acquire) != sid
        || !state.is_running.load(Ordering::Acquire)
        || revision.load(Ordering::Acquire) != version
        || !mode.allow_size(state, size)
        || !ceiling_allows(*state.stream_ceiling.read(), size)
    {
        return;
    }
    let mut candidate = video.lock().candidate(size);
    let Some(source) = candidate.dimensions() else {
        return;
    };
    let dst = size.fit(source);
    let settings = Settings {
        codec: *state.selected_codec.read(),
        fps: state.target_fps.load(Ordering::Relaxed),
        bitrate_kbps: supervisor::video_budget(state),
    };
    let started = Instant::now();
    let current = || current_probe(state, sid, revision, version, started);
    if let Err(error) = candidate.prepare_while(settings, current) {
        tracing::warn!(%error, ?size, "keeping current stream resolution");
        return;
    } else {
        let mut slot = video.lock();
        let _guard = state.session_lifecycle_lock.lock();
        if !current_probe(state, sid, revision, version, started)
            || !mode.allow_size(state, size)
            || !ceiling_allows(*state.stream_ceiling.read(), size)
            || !slot.install(&mut candidate)
        {
            return;
        }
        *state.stream_size.write() = size;
        tracing::info!(?size, ?dst, "stream resolution changed");
    }
    if state.session_id.load(Ordering::Acquire) == sid {
        state.force_keyframe.store(true, Ordering::Release);
        state.keyframe_notify.notify_one();
    }
}

fn current_probe(
    state: &ServerState,
    sid: u64,
    revision: &AtomicU64,
    version: u64,
    started: Instant,
) -> bool {
    state.session_id.load(Ordering::Acquire) == sid
        && state.is_running.load(Ordering::Acquire)
        && revision.load(Ordering::Acquire) == version
        && started.elapsed() < Duration::from_secs(5)
}

#[tokio::test]
async fn late_disconnect_keeps_the_next_clients_confirmed_channel() {
    use core_transport::secure::Control;
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.session_id.store(71, Ordering::Release);
    let host = Control::server(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
    let addr = host.raw.local_addr().unwrap();
    let raw = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let client = async {
        let client = Control::connect(raw, addr, 55).await.unwrap();
        let hello = ControlMessage::ClientHello(core_protocol::ClientHello {
            client_token: 55,
            ..Default::default()
        });
        client
            .send_to(&hello.to_packet().unwrap(), addr)
            .await
            .unwrap();
        let mut reply = [0; 32];
        let (len, _) = client.recv_from(&mut reply).await.unwrap();
        assert_eq!(&reply[..len], b"ready");
    };
    let server = async {
        let mut wire = [0; 512];
        let mut plain = [0; 512];
        loop {
            let (n, src) = host.raw.recv_from(&mut wire).await.unwrap();
            if host
                .incoming(src, 55, &wire[..n], &mut plain)
                .await
                .is_some()
            {
                assert!(disconnect_client(
                    &state,
                    &host,
                    71,
                    "client_manual_reconnect",
                    || {}
                ));
                assert!(state.reconnect_pending(Instant::now()));
                host.raw.writable().await.unwrap();
                host.try_accept_session(src, 72, b"ready", Instant::now() + Duration::from_secs(2))
                    .unwrap();
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(client, server)
    })
    .await
    .unwrap();
}

#[test]
fn incoming_control_validation_enforces_bounds_and_allows_clamped_hello_fps() {
    let mut hello = core_protocol::ClientHello {
        target_fps: 240,
        dpi_scale: 1.0,
        screen_width: 1920,
        screen_height: 1080,
        supported_codecs: vec![VideoCodec::H264],
        ..Default::default()
    };
    assert!(validate_incoming_control(&ControlMessage::ClientHello(hello.clone()), 60).is_ok());
    hello.target_fps = 0;
    assert!(validate_incoming_control(&ControlMessage::ClientHello(hello.clone()), 60).is_ok());
    hello.dpi_scale = f32::NAN;
    assert!(validate_incoming_control(&ControlMessage::ClientHello(hello.clone()), 60).is_err());
    hello.dpi_scale = 1.0;
    hello.target_fps = 60;
    assert!(validate_incoming_control(
        &ControlMessage::ClientHelloWithRate {
            hello: hello.clone(),
            video_kbps: 500
        },
        60
    )
    .is_err());
    assert!(validate_incoming_control(
        &ControlMessage::ClientStats {
            session_id: 1,
            rtt_us: 1000,
            jitter_us: 100,
            decode_latency_us: 100,
            render_latency_us: 100,
            packet_loss_rate: f32::NAN,
            nack_sent_count: 0,
        },
        60
    )
    .is_err());
    assert!(validate_incoming_control(
        &ControlMessage::Nack {
            session_id: 1,
            frame_id: 1,
            missing_packet_indices: vec![2, 2],
        },
        60
    )
    .is_err());
    assert!(validate_incoming_control(
        &ControlMessage::Nack {
            session_id: 1,
            frame_id: 1,
            missing_packet_indices: (0..33).collect(),
        },
        60
    )
    .is_err());
    assert!(validate_incoming_control(
        &ControlMessage::ChangeStreamSettings {
            session_id: 1,
            target_bitrate_kbps: 500,
            target_fps: 60,
        },
        60
    )
    .is_err());
}

#[test]
fn control_receive_buffers_fit_max_packet_and_lan_ip_classification() {
    assert_eq!(CONTROL_PLAIN_BUF, 4097);
    assert_eq!(CONTROL_WIRE_BUF, 4121);
    assert!(is_local_lan_ip("127.0.0.1".parse().unwrap()));
    assert!(is_local_lan_ip("192.168.1.5".parse().unwrap()));
    assert!(is_local_lan_ip("169.254.1.5".parse().unwrap()));
    assert!(is_local_lan_ip("fd00::1".parse().unwrap()));
    assert!(is_local_lan_ip("fe80::1".parse().unwrap()));
    assert!(!is_local_lan_ip("100.64.0.10".parse().unwrap()));
    assert!(!is_local_lan_ip("8.8.8.8".parse().unwrap()));
}

#[test]
fn resize_checks_stream_ceiling_before_locking_video() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let video = Mutex::new(Pipeline::default());
    state.session_id.store(5, Ordering::Release);
    *state.stream_ceiling.write() = StreamSize::P540;
    *state.stream_size.write() = StreamSize::P540;
    let _held = video.lock();
    resize(
        &state,
        &video,
        5,
        StreamSize::P720,
        &AtomicU64::new(1),
        1,
        feedback::Mode::Legacy,
    );
    assert_eq!(*state.stream_size.read(), StreamSize::P540);
}

#[tokio::test]
async fn delayed_probe_does_not_hold_session() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    let src = "127.0.0.1:1234".parse().unwrap();
    state.session_id.store(7, Ordering::Release);
    *state.client_control_endpoint.write() = Some(src);
    let mut setup = tokio::task::JoinSet::new();
    let peer = state.clone();
    let started = Instant::now();
    setup.spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(500));
        assert!(!current_probe(&peer, 7, &AtomicU64::new(1), 1, started));
    });
    assert!(active_pong(&state, src, 7, 1, 1).is_some());
    let release = InputPacket::new(7, 3, core_protocol::InputEvent::keyboard(29, false, false));
    assert!(accept_input(&mut Some((7, 2)), 7, &release));
    assert!(!current_probe(&state, 7, &AtomicU64::new(2), 1, started));
    state.session_id.store(0, Ordering::Release);
    assert!(setup.try_join_next().is_none());
    setup.join_next().await.unwrap().unwrap();
}

async fn stream_report(
    socket: &core_transport::secure::Control,
    state: &ServerState,
    mic_command: &MicCommand,
    active_sid: u64,
    sequence: u64,
    src: SocketAddr,
) {
    if state.session_id.load(Ordering::Acquire) != active_sid {
        return;
    }
    let (width, height) = state.stream_size.read().fit((
        state.display_width.load(Ordering::Relaxed),
        state.display_height.load(Ordering::Relaxed),
    ));
    let report = ControlMessage::StreamReport {
        mic_generation: if mic_command.session == active_sid {
            mic_command.generation
        } else {
            0
        },
        session_id: active_sid,
        sequence,
        width,
        height,
        capture_us: state.capture_us.swap(0, Ordering::Relaxed),
        encode_us: state.encode_us.swap(0, Ordering::Relaxed),
        mic_ready: state.virtual_mic.lock().as_ref().map(|mic| mic.ready()),
    };
    if let Ok(bytes) = report.to_packet() {
        let _ = socket.send_session(active_sid, &bytes, src).await;
    }
}
