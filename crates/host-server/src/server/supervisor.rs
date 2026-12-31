use super::*;
use crate::virtual_display::VirtualOutputId;
#[derive(Default)]
pub(crate) struct RestoreRetry {
    deadline: Option<Instant>,
    failures: u32,
}

impl RestoreRetry {
    pub(crate) fn due(&self, now: Instant, sid: u64, active: bool) -> bool {
        active && sid == 0 && self.deadline.is_none_or(|t| now >= t)
    }
    pub(crate) fn publish(
        &mut self,
        state: &ServerState,
        now: Instant,
        active: bool,
        failed: bool,
    ) {
        state
            .privacy_display_enabled
            .store(active, Ordering::Release);
        state.restore_failed.store(failed, Ordering::Release);
        if active && failed {
            self.deadline = Some(now + Duration::from_secs(1 << self.failures.min(5)));
            self.failures = self.failures.saturating_add(1);
        } else {
            *self = Self::default();
        }
    }
}

pub(super) struct Runtime {
    pub control_socket: Arc<core_transport::secure::Control>,
    pub video_socket: Arc<core_transport::secure::Media>,
    pub video: Arc<Mutex<Pipeline>>,
    pub paced_sender: Arc<PacedSender<core_transport::secure::Media>>,
    pub tasks: [tokio::task::JoinHandle<()>; 4],
    pub threads: [std::thread::JoinHandle<()>; 2],
}
fn dxgi_retry_deadline(started: Instant, now: Instant) -> Option<Instant> {
    let deadline = started + Duration::from_secs(1);
    (now < deadline).then_some(deadline)
}

#[derive(Default)]
struct CaptureBackoff {
    failures: u32,
}

impl CaptureBackoff {
    const STABLE_AFTER: Duration = Duration::from_secs(10);
    const MAX_SHIFT: u32 = 4;

    fn delay(&self) -> Duration {
        Duration::from_secs(1u64 << self.failures.min(Self::MAX_SHIFT))
    }

    fn note_failure(&mut self, alive_for: Duration) -> Duration {
        if alive_for >= Self::STABLE_AFTER {
            self.failures = 0;
        }
        let delay = self.delay();
        self.failures = self.failures.saturating_add(1);
        delay
    }

    fn note_open_failure(&mut self) -> Duration {
        let delay = self.delay();
        self.failures = self.failures.saturating_add(1);
        delay
    }

    fn reset_if_stable(&mut self, alive_for: Duration) {
        if alive_for >= Self::STABLE_AFTER {
            self.failures = 0;
        }
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

#[derive(Default)]
struct IdrRetry {
    last_sid: u64,
    last_request: Option<Instant>,
}

impl IdrRetry {
    const INTERVAL: Duration = Duration::from_millis(500);

    fn try_arm(&mut self, sid: u64, now: Instant) -> bool {
        if sid == 0 {
            return false;
        }
        if self.last_sid != sid {
            self.last_sid = sid;
            self.last_request = None;
        }
        let allowed = self
            .last_request
            .is_none_or(|at| now.saturating_duration_since(at) >= Self::INTERVAL);
        if allowed {
            self.last_request = Some(now);
        }
        allowed
    }

    fn poll_waiting(
        &mut self,
        sid: u64,
        waiting: bool,
        force_keyframe: bool,
        now: Instant,
    ) -> (bool, Option<Duration>) {
        if self.last_sid != sid {
            self.last_sid = sid;
            self.last_request = None;
        }
        if sid == 0 || !waiting {
            self.last_request = None;
            return (false, None);
        }
        if force_keyframe {
            let at = *self.last_request.get_or_insert(now);
            let elapsed = now.saturating_duration_since(at);
            return (false, Some(Self::INTERVAL.saturating_sub(elapsed)));
        }
        match self.last_request {
            Some(at) => {
                let elapsed = now.saturating_duration_since(at);
                if elapsed >= Self::INTERVAL {
                    self.last_request = Some(now);
                    (true, Some(Self::INTERVAL))
                } else {
                    (false, Some(Self::INTERVAL - elapsed))
                }
            }
            None => {
                self.last_request = Some(now);
                (true, Some(Self::INTERVAL))
            }
        }
    }
}

fn snapshot_refresh_interval(fps: u32) -> Duration {
    let period_us = 1_000_000u64 / u64::from(fps.max(1));
    Duration::from_micros(period_us).min(Duration::from_millis(80))
}

fn snapshot_refresh_wait(fps: u32, elapsed: Duration) -> Duration {
    snapshot_refresh_interval(fps).saturating_sub(elapsed)
}

fn restore_snapshot_request(
    refresh: bool,
    error: &EncodeError,
    keyframe: &AtomicBool,
    deferred: &AtomicBool,
) {
    if refresh || !matches!(error, EncodeError::Busy) {
        keyframe.store(true, Ordering::Release);
    } else {
        deferred.store(true, Ordering::Release);
    }
}

fn rollback_capture_target(
    state: &ServerState,
    failed_monitor: u32,
    failed_cursor: bool,
    previous_monitor: u32,
    previous_cursor: bool,
) {
    let _ = state.target_monitor_index.compare_exchange(
        failed_monitor,
        previous_monitor,
        Ordering::SeqCst,
        Ordering::Acquire,
    );
    let _ = state.local_cursor_enabled.compare_exchange(
        failed_cursor,
        previous_cursor,
        Ordering::SeqCst,
        Ordering::Acquire,
    );
}

fn should_skip_failed_switch(
    failed_switch: Option<(u32, bool, Instant)>,
    target_monitor: u32,
    target_cursor: bool,
    now: Instant,
) -> bool {
    failed_switch
        .is_some_and(|(m, c, until)| m == target_monitor && c == target_cursor && now < until)
}

#[test]
fn rapid_dxgi_closures_cannot_spin_after_successful_open() {
    let start = Instant::now();
    let mut at = start;
    for _ in 0..10 {
        at = dxgi_retry_deadline(at, at + Duration::from_millis(50)).unwrap();
    }
    assert_eq!(at - start, Duration::from_secs(10));
    assert_eq!(dxgi_retry_deadline(start, at), None);
}

#[test]
fn capture_backoff_grows_until_stable_run() {
    let mut backoff = CaptureBackoff::default();
    assert_eq!(
        backoff.note_failure(Duration::from_secs(1)),
        Duration::from_secs(1)
    );
    assert_eq!(
        backoff.note_failure(Duration::from_secs(2)),
        Duration::from_secs(2)
    );
    assert_eq!(
        backoff.note_failure(Duration::from_secs(3)),
        Duration::from_secs(4)
    );
    backoff.reset_if_stable(Duration::from_secs(5));
    assert_eq!(backoff.note_open_failure(), Duration::from_secs(8));
    assert_eq!(backoff.note_open_failure(), Duration::from_secs(16));
    assert_eq!(backoff.note_open_failure(), Duration::from_secs(16));
    backoff.reset_if_stable(Duration::from_secs(10));
    assert_eq!(backoff.note_open_failure(), Duration::from_secs(1));
}

#[test]
fn idr_retry_coalesces_bursts_and_retries_waiting_queue() {
    let mut retry = IdrRetry::default();
    let t0 = Instant::now();
    assert!(!retry.try_arm(0, t0));
    assert!(retry.try_arm(1, t0));
    assert!(!retry.try_arm(1, t0 + Duration::from_millis(100)));
    assert_eq!(
        retry.poll_waiting(1, true, false, t0 + Duration::from_millis(100)),
        (false, Some(Duration::from_millis(400)))
    );
    assert_eq!(
        retry.poll_waiting(1, true, false, t0 + Duration::from_millis(500)),
        (true, Some(Duration::from_millis(500)))
    );
    assert_eq!(
        retry.poll_waiting(1, false, false, t0 + Duration::from_millis(520)),
        (false, None)
    );
    assert!(retry.try_arm(2, t0 + Duration::from_millis(520)));
    assert_eq!(
        retry.poll_waiting(2, true, true, t0 + Duration::from_millis(530)),
        (false, Some(Duration::from_millis(490)))
    );
}

#[test]
fn deferred_snapshot_wait_and_busy_restore_avoid_extra_idr() {
    assert_eq!(
        snapshot_refresh_wait(60, Duration::from_millis(6)),
        Duration::from_micros(10_666)
    );
    assert_eq!(
        snapshot_refresh_wait(144, Duration::from_millis(7)),
        Duration::ZERO
    );
    assert_eq!(snapshot_refresh_interval(0), Duration::from_millis(80));
    let keyframe = AtomicBool::new(false);
    let deferred = AtomicBool::new(false);
    restore_snapshot_request(false, &EncodeError::Busy, &keyframe, &deferred);
    assert!(!keyframe.load(Ordering::Acquire));
    assert!(deferred.load(Ordering::Acquire));
    deferred.store(false, Ordering::Release);
    restore_snapshot_request(true, &EncodeError::Busy, &keyframe, &deferred);
    assert!(keyframe.load(Ordering::Acquire));
    assert!(!deferred.load(Ordering::Acquire));
    keyframe.store(false, Ordering::Release);
    restore_snapshot_request(false, &EncodeError::DeviceLost, &keyframe, &deferred);
    assert!(keyframe.load(Ordering::Acquire));
    assert!(!deferred.load(Ordering::Acquire));
}

#[test]
fn failed_capture_switch_rolls_back_monitor_and_cursor_without_clobbering_updates() {
    let state = RemoteWardHost::new(HostConfig::default()).state();
    state.target_monitor_index.store(1, Ordering::SeqCst);
    state.local_cursor_enabled.store(true, Ordering::SeqCst);
    rollback_capture_target(&state, 1, true, 0, false);
    assert_eq!(state.target_monitor_index.load(Ordering::Acquire), 0);
    assert!(!state.local_cursor_enabled.load(Ordering::Acquire));
    let until = Instant::now() + Duration::from_millis(500);
    assert!(should_skip_failed_switch(
        Some((1, true, until)),
        1,
        true,
        Instant::now()
    ));
    assert!(!should_skip_failed_switch(
        Some((1, true, until)),
        0,
        true,
        Instant::now()
    ));
    assert!(!should_skip_failed_switch(
        Some((1, true, until)),
        1,
        true,
        until
    ));
    state.target_monitor_index.store(2, Ordering::SeqCst);
    state.local_cursor_enabled.store(true, Ordering::SeqCst);
    rollback_capture_target(&state, 1, false, 0, true);
    assert_eq!(state.target_monitor_index.load(Ordering::Acquire), 2);
    assert!(state.local_cursor_enabled.load(Ordering::Acquire));
}

fn take_snapshot_request(keyframe: &AtomicBool, deferred: &AtomicBool) -> Option<bool> {
    let refresh = keyframe.swap(false, Ordering::AcqRel);
    let pending = deferred.swap(false, Ordering::AcqRel);
    (refresh || pending).then_some(refresh)
}

#[test]
fn fps_limited_final_frame_is_flushed_once_and_idr_wins() {
    let refresh = AtomicBool::new(false);
    let pending = AtomicBool::new(true);
    assert_eq!(take_snapshot_request(&refresh, &pending), Some(false));
    assert_eq!(take_snapshot_request(&refresh, &pending), None);
    pending.store(true, Ordering::Release);
    refresh.store(true, Ordering::Release);
    assert_eq!(take_snapshot_request(&refresh, &pending), Some(true));
    assert_eq!(take_snapshot_request(&refresh, &pending), None);
}

impl RemoteWardHost {
    pub(super) async fn supervise(
        &self,
        runtime: Runtime,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let Runtime {
            control_socket,
            video_socket,
            video,
            paced_sender,
            tasks: [stun_task, discovery_task, control_task, watchdog_task],
            threads: [hole_punch_thread, nack_thread],
        } = runtime;
        // 3. Запуск конвейера захвата и кодирования кадров

        // Структура исходящего кадра для развязки захвата экрана и сетевой отправки с пейсингом
        struct OutgoingVideoFrame {
            queued_at: Option<Instant>,
            keyframe: bool,
            generation: host_encode::Generation,
            session_id: u64,
            frame_id: u32,
            packet_count: usize,
            packets: Vec<Vec<u8>>,
            target_addr: SocketAddr,
        }

        // Выделенный асинхронный поток отправки видеопакетов (WGC больше не блокируется пейсингом!)
        const PACKET_POOL_CAPACITY: usize = 8;
        const PREALLOCATED_PACKETS_PER_FRAME: usize = 64;
        let (sender_tx, mut sender_rx) = tokio::sync::mpsc::channel::<()>(1);
        let outgoing = Arc::new(Mutex::new(core_transport::ReferenceQueue::<
            OutgoingVideoFrame,
        >::new(4)));
        let outgoing_worker = outgoing.clone();
        let outgoing_supervisor = outgoing.clone();
        let idr_retry = Arc::new(Mutex::new(IdrRetry::default()));
        let idr_retry_sender = Arc::clone(&idr_retry);
        let idr_retry_output = Arc::clone(&idr_retry);
        let (packet_pool_tx, packet_pool_rx) =
            std::sync::mpsc::sync_channel::<Vec<Vec<u8>>>(PACKET_POOL_CAPACITY);
        for _ in 0..PACKET_POOL_CAPACITY {
            let mut preallocated = Vec::with_capacity(PREALLOCATED_PACKETS_PER_FRAME);
            for _ in 0..PREALLOCATED_PACKETS_PER_FRAME {
                preallocated.push(Vec::with_capacity(
                    core_protocol::DatagramHeader::SIZE + core_protocol::DEFAULT_MAX_PAYLOAD_SIZE,
                ));
            }
            let _ = packet_pool_tx.try_send(preallocated);
        }
        let is_running_sender = Arc::clone(&self.state.is_running);
        let paced_sender_worker = Arc::clone(&paced_sender);

        let packet_pool_tx_capture = packet_pool_tx.clone();
        let sender_state = Arc::clone(&self.state);
        let video_sender_thread = std::thread::Builder::new()
            .name("video-sender".into())
            .spawn(move || {
                let mut history: Option<(u64, host_encode::Generation)> = None;
                while is_running_sender.load(Ordering::Relaxed) {
                    let next = outgoing_worker.lock().pop_front();
                    match next {
                        Some(frame) => {
                            if !frame.generation.is_active()
                                || frame.session_id
                                    != sender_state.session_id.load(Ordering::Acquire)
                            {
                                let _ = packet_pool_tx.try_send(frame.packets);
                                continue;
                            }
                            if history.as_ref().is_none_or(|(sid, generation)| {
                                *sid != frame.session_id || !generation.is_active()
                            }) {
                                paced_sender_worker.nack_buffer().lock().clear();
                                history = Some((frame.session_id, frame.generation.clone()));
                            }
                            let active = || is_running_sender.load(Ordering::Acquire)
                                && frame.generation.is_active()
                                && frame.session_id == sender_state.session_id.load(Ordering::Acquire);
                            let start = Instant::now();
                            let result = paced_sender_worker.send_frame_while(
                                frame.frame_id,
                                &frame.packets[..frame.packet_count],
                                frame.target_addr,
                                active,
                            );
                            let sent = result.as_ref().map_or_else(|(n, _)| *n, |n| *n);
                            tracing::trace!(frame_id = frame.frame_id, keyframe = frame.keyframe,
                                sent, total = frame.packet_count,
                                duration_us = start.elapsed().as_micros() as u64, "frame sent");
                            if active() {
                                let send_duration = start.elapsed();
                                sender_state.measure(frame.session_id, |s| {
                                    if let Some(at) = frame.queued_at {
                                        s.queue_max_us = s.queue_max_us.max(start.duration_since(at).as_micros() as u64);
                                    }
                                    s.send_max_us = s.send_max_us.max(send_duration.as_micros() as u64);
                                    if result.is_ok() && sent == frame.packet_count {
                                        s.video_sent += 1;
                                        s.last_sent_id = Some(frame.frame_id);
                                    } else {
                                        s.video_send_errors += 1;
                                    }
                                });
                                sender_state.video_packets_sent_window.fetch_add(sent as u32, Ordering::Relaxed);
                                if let Err((_, e)) = result {
                                    tracing::warn!(sent, total = frame.packet_count, %e, "video send failed");
                                    let broken = {
                                        let mut queue = outgoing_worker.lock();
                                        active()
                                            && queue.invalidate_chain(
                                                |next| next.keyframe,
                                                |old| {
                                                    sender_state.measure(old.session_id, |s| s.queue_discards += 1);
                                                    let _ = packet_pool_tx.try_send(old.packets);
                                                },
                                            )
                                    };
                                    if broken
                                        && idr_retry_sender
                                            .lock()
                                            .try_arm(frame.session_id, Instant::now())
                                    {
                                        sender_state.force_keyframe.store(true, Ordering::Release);
                                        sender_state.keyframe_notify.notify_one();
                                    }
                                }
                            }
                            let _ = packet_pool_tx.try_send(frame.packets);
                        }
                        None => {
                            if sender_rx.blocking_recv().is_none() {
                                break;
                            }
                        }
                    }
                }
            })?;

        let capture_paused = Arc::new(AtomicBool::new(false));
        let encoder_clone = Arc::clone(&video);
        let capture_paused_clone = Arc::clone(&capture_paused);
        let last_capture_frame_at = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));
        let deferred = Arc::new(AtomicBool::new(false));
        let capture_deferred = deferred.clone();
        let last_capture_frame_at_cb = Arc::clone(&last_capture_frame_at);
        let stream_start_instant = Instant::now();

        // 4. Запуск фонового захвата системного звука Windows (WASAPI Loopback)
        let state_audio = Arc::clone(&self.state);
        let state_audio_active = Arc::clone(&self.state);
        let video_socket_audio = Arc::clone(&video_socket);
        let mut audio_tx = crate::audio::AudioTx::default();
        let audio_restart_needed = Arc::new(AtomicBool::new(false));
        let audio_restart_active = Arc::clone(&audio_restart_needed);
        let audio_restart_cb = Arc::clone(&audio_restart_needed);

        let audio_capture = match crate::audio_capture::WasapiAudioCapture::start_with_active_check(
            move || {
                let active = state_audio_active.session_id.load(Ordering::Relaxed) != 0
                    && state_audio_active.client_endpoint.read().is_some()
                    && state_audio_active
                        .host_audio_enabled
                        .load(Ordering::Relaxed);
                if !active {
                    audio_restart_active.store(true, Ordering::Release);
                }
                active
            },
            move |pcm_data, timestamp_us| {
                if !state_audio.host_audio_enabled.load(Ordering::Relaxed) {
                    audio_restart_cb.store(true, Ordering::Release);
                    audio_tx.restart();
                    return;
                }
                if audio_restart_cb.swap(false, Ordering::AcqRel) {
                    audio_tx.restart();
                }
                if let Some(target_addr) = *state_audio.client_endpoint.read() {
                    let active_sid = state_audio.session_id.load(Ordering::Relaxed);
                    state_audio.measure(active_sid, |s| s.audio_chunks += 1);
                    audio_tx.send(
                        active_sid,
                        core_protocol::ChannelId::AudioHostToClient,
                        timestamp_us,
                        pcm_data,
                        |datagram| {
                            let sent = video_socket_audio.send_to(datagram, target_addr).is_ok();
                            state_audio.measure_audio(active_sid, sent);
                            let counter = if sent {
                                &state_audio.audio_packets_sent_window
                            } else {
                                &state_audio.audio_send_errors_window
                            };
                            counter.fetch_add(1, Ordering::Relaxed);
                        },
                    );
                }
            },
        ) {
            Ok(cap) => Some(cap),
            Err(e) => {
                tracing::warn!("WASAPI Loopback аудиозахват недоступен: {:?}", e);
                None
            }
        };

        let output_state = Arc::clone(&self.state);
        let output_tx = sender_tx.downgrade();
        let packet_pool = Mutex::new(packet_pool_rx);
        let output: Output = Arc::new(move |unit| {
            if !output_state.is_running.load(Ordering::Acquire)
                || output_state.session_id.load(Ordering::Acquire) != unit.session_id
            {
                return false;
            }
            let Some(target_addr) = *output_state.client_endpoint.read() else {
                return false;
            };
            let Some(tx) = output_tx.upgrade() else {
                return false;
            };
            let mut packets = packet_pool
                .lock()
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(PREALLOCATED_PACKETS_PER_FRAME));
            // There is one producer per stream. Commit the wire ID only after packetization.
            let frame_id = output_state.frame_counter.load(Ordering::Relaxed) as u32;
            let packet_count = match FramePacketizer::packetize_into_pool(
                unit.session_id,
                frame_id,
                unit.timestamp_us,
                unit.keyframe,
                unit.bytes,
                core_protocol::DEFAULT_MAX_PAYLOAD_SIZE,
                &mut packets,
            ) {
                Ok(n) if n > 0 => n,
                failure => {
                    let _ = packet_pool_tx_capture.try_send(packets);
                    tracing::warn!(?failure, "discarded invalid video unit");
                    let waiting = outgoing.lock().is_waiting();
                    if (unit.keyframe || waiting)
                        && idr_retry_output
                            .lock()
                            .try_arm(unit.session_id, Instant::now())
                    {
                        output_state.force_keyframe.store(true, Ordering::Release);
                        output_state.keyframe_notify.notify_one();
                    }
                    return false;
                }
            };
            tracing::trace!(
                frame_id,
                pts_us = unit.timestamp_us,
                encode_us = unit.encode_us,
                bytes = unit.bytes.len(),
                keyframe = unit.keyframe,
                "encoded"
            );
            output_state.encode_us.store(
                unit.encode_us.clamp(1, u32::MAX as u64) as u32,
                Ordering::Relaxed,
            );
            output_state.frame_counter.fetch_add(1, Ordering::Relaxed);
            let mut queue = outgoing.lock();
            if !unit.generation.is_active()
                || output_state.session_id.load(Ordering::Acquire) != unit.session_id
            {
                let _ = packet_pool_tx_capture.try_send(packets);
                return false;
            }
            let mut discarded = 0;
            let broken = queue.push(
                OutgoingVideoFrame {
                    queued_at: output_state.diagnostics.as_ref().map(|_| Instant::now()),
                    keyframe: unit.keyframe,
                    generation: unit.generation,
                    session_id: unit.session_id,
                    frame_id,
                    packet_count,
                    packets,
                    target_addr,
                },
                unit.keyframe,
                |old| {
                    discarded += 1;
                    let _ = packet_pool_tx_capture.try_send(old.packets);
                },
            );
            drop(queue);
            output_state.measure(unit.session_id, |s| {
                s.encoded += 1;
                s.encoded_bytes += unit.bytes.len() as u64;
                s.encode_max_us = s.encode_max_us.max(unit.encode_us);
                s.keyframes += u32::from(unit.keyframe);
                s.queue_discards += discarded;
                s.queue_overflows += u32::from(broken);
            });
            if broken {
                if idr_retry_output
                    .lock()
                    .try_arm(unit.session_id, Instant::now())
                {
                    output_state.force_keyframe.store(true, Ordering::Release);
                    output_state.keyframe_notify.notify_one();
                }
                return false;
            }
            !matches!(
                tx.try_send(()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
            )
        });

        let state_capture = Arc::clone(&self.state);
        let injector_frame = Arc::clone(&self.input_injector);
        let output_supervisor = Arc::clone(&output);
        let comparison = std::env::var("REMOTE_WARD_ENCODER_PROBE")
            .ok()
            .and_then(|value| {
                let request = encoder_setup::profile(&value);
                if request.is_none() {
                    tracing::warn!(
                        "invalid REMOTE_WARD_ENCODER_PROBE; expected h264,60,15000,720p"
                    );
                }
                request
            });
        let requested = AtomicBool::new(comparison.is_some());
        let on_frame: FrameCallback =
            Arc::new(move |texture, device, width, height, backend, frame_time| {
                let timestamp_us = stream_start_instant.elapsed().as_micros() as u64;
                let mut slot = encoder_clone.lock();
                if capture_paused_clone.load(Ordering::Acquire) {
                    return Ok(());
                }
                // SAFETY: Both capture backends lend the device and texture only for this callback.
                let frame = unsafe {
                    CaptureFrame::borrow(
                        &texture,
                        &device,
                        (width, height),
                        backend == CaptureBackend::Wgc,
                    )?
                };
                if slot.ensure_source(&frame)? {
                    state_capture.display_width.store(width, Ordering::Relaxed);
                    state_capture
                        .display_height
                        .store(height, Ordering::Relaxed);
                    sync_injector_region(
                        &injector_frame,
                        state_capture.target_monitor_index.load(Ordering::Relaxed),
                        width,
                        height,
                    );
                    let _guard = state_capture.session_lifecycle_lock.lock();
                    if capture_paused_clone.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    state_capture.set_capture_backend_locked(Some(backend));
                    if requested.swap(false, Ordering::AcqRel)
                        && state_capture.session_id.load(Ordering::Acquire) == 0
                    {
                        if let Some((limit, settings)) = comparison {
                            if let Err(error) = slot.start_encoder_probe(limit, settings) {
                                tracing::warn!(%error, "encoder comparison unavailable");
                            }
                        }
                    }
                    state_capture.capture_primed.store(true, Ordering::Release);
                }
                let session_id = state_capture.session_id.load(Ordering::Acquire);
                if session_id == 0 {
                    capture_deferred.store(false, Ordering::Release);
                    slot.retain(&frame);
                    return Ok(());
                }
                let settings = Settings {
                    codec: *state_capture.selected_codec.read(),
                    fps: state_capture.target_fps.load(Ordering::Relaxed),
                    bitrate_kbps: video_budget(&state_capture),
                };
                capture_deferred.store(false, Ordering::Release);
                let refresh = state_capture.force_keyframe.swap(false, Ordering::AcqRel);
                let info = FrameInfo {
                    session_id,
                    timestamp_us,
                    refresh,
                    settings,
                };
                let age = frame_time.age_us();
                state_capture.capture_us.store(age, Ordering::Relaxed);
                state_capture.measure(session_id, |s| {
                    s.captured += 1;
                    s.capture_age_max_us = s.capture_age_max_us.max(age);
                });
                match slot.submit(&frame, info, &output) {
                    Ok(()) => {
                        *last_capture_frame_at_cb.lock() = Instant::now();
                    }
                    Err(error) => {
                        state_capture.measure(session_id, |s| match error {
                            EncodeError::Busy => s.encoder_busy += 1,
                            _ => s.encode_errors += 1,
                        });
                        if refresh || !matches!(error, EncodeError::Busy) {
                            state_capture.force_keyframe.store(true, Ordering::Release);
                            state_capture.keyframe_notify.notify_one();
                        } else if !capture_deferred.swap(true, Ordering::AcqRel) {
                            state_capture.keyframe_notify.notify_one();
                        }
                        if !matches!(error, EncodeError::Busy) {
                            tracing::warn!(%error,"video submission failed");
                        }
                    }
                }
                Ok(())
            });

        // Запуск начальной сессии захвата (WGC с автоматическим отказоустойчивым переключением на DXGI)
        let initial_monitor = self.state.target_monitor_index.load(Ordering::Relaxed);
        let initial_cursor = self.state.local_cursor_enabled.load(Ordering::Relaxed);
        let separate_cursor_flag = Arc::clone(&self.state.separate_cursor_flag);
        let cursor_state = Arc::clone(&self.state);
        let cursor_callback: host_capture::CursorUpdateCallback = Arc::new(move |update| {
            let active_sid = cursor_state.session_id.load(Ordering::Acquire);
            if !cursor_state.cursor_eligible(active_sid) {
                return;
            }
            if cursor_state
                .cursor_stream
                .lock()
                .queue_update(active_sid, update)
            {
                cursor_state.cursor_notify.notify_one();
            }
        });
        let cursor_task = spawn_cursor_sender(Arc::clone(&self.state), Arc::clone(&control_socket));

        let capture_rate = Arc::new(AtomicU32::new(15));
        let capture_hooks = CaptureHooks {
            target_fps: Arc::clone(&capture_rate),
            on_frame: Arc::clone(&on_frame),
            separate_cursor: Arc::clone(&separate_cursor_flag),
            cursor_callback: Arc::clone(&cursor_callback),
        };
        let mut capture_session: Option<ScreenCaptureSession> = match start_capture_blocking(
            initial_monitor,
            None,
            !initial_cursor,
            false,
            capture_hooks.clone(),
        )
        .await
        {
            Ok(sess) => Some(sess),
            Err(e) => {
                self.state.is_running.store(false, Ordering::SeqCst);
                self.state.set_capture_backend(None);
                self.state.cursor_notify.notify_one();
                self.input_injector.release_all();
                capture_paused.store(true, Ordering::SeqCst);
                reset_video(&video).await;
                drop(on_frame);
                drop(sender_tx);
                shutdown_tasks_and_threads(
                    [
                        stun_task,
                        discovery_task,
                        control_task,
                        watchdog_task,
                        cursor_task,
                    ],
                    audio_capture,
                    [hole_punch_thread, video_sender_thread, nack_thread],
                )
                .await;
                return Err(Box::new(e));
            }
        };

        let (init_backend, init_w, init_h) = {
            let sess = capture_session.as_ref().expect("just initialized");
            (sess.backend, sess.width, sess.height)
        };
        self.state.set_capture_backend(Some(init_backend));

        self.state.display_width.store(init_w, Ordering::Relaxed);
        self.state.display_height.store(init_h, Ordering::Relaxed);
        sync_injector_region_blocking(&self.input_injector, initial_monitor, init_w, init_h).await;

        tracing::info!(
            "Сессия захвата экрана запущена [{:?}, монитор #{}]: разрешение дисплея {}x{}",
            init_backend,
            initial_monitor,
            init_w,
            init_h
        );

        // Цикл наблюдения за переключением мониторов, приватным дисплеем, закрытием WGC и восстановлением захвата
        let mut current_monitor = initial_monitor;
        let mut saved_physical_monitor = initial_monitor;
        let mut current_cursor = initial_cursor;
        let mut capture_dead = false;
        let mut next_capture_retry = Instant::now();
        let mut last_capture_started_at = Instant::now();
        let mut last_wake_pulse = Instant::now() - Duration::from_secs(30);
        let supervisor_state = Arc::clone(&self.state);
        let supervisor_injector = Arc::clone(&self.input_injector);
        let control_socket_ack = Arc::clone(&control_socket);
        let virtual_display = Arc::new(parking_lot::Mutex::new(VirtualDisplayManager::default()));

        let pause_capture = || {
            let _guard = supervisor_state.session_lifecycle_lock.lock();
            capture_paused.store(true, Ordering::Release);
            supervisor_state.set_capture_backend_locked(None);
            if supervisor_state
                .capture_primed
                .swap(false, Ordering::AcqRel)
            {
                supervisor_injector.release_all();
            }
        };
        let mut retry = RestoreRetry::default();
        let mut desktop = desktop::Desktop::default();
        let mut timer = None;
        let mut capture_backoff = CaptureBackoff::default();
        let mut failed_switch: Option<(u32, bool, Instant)> = None;
        let mut refresh_task: Option<tokio::task::JoinHandle<Option<Duration>>> = None;
        let mut refresh_retry_at: Option<Instant> = None;
        let mut recorder = super::diagnostics::Recorder::default();
        let mut next_sleep = Duration::from_millis(100);
        loop {
            let should_stop = tokio::select! {
                Ok(()) = tokio::signal::ctrl_c() => {
                    tracing::info!("Получен сигнал завершения (Ctrl+C). Остановка сервера...");
                    true
                }
                _ = supervisor_state.privacy_notify.notified() => false,
                _ = supervisor_state.keyframe_notify.notified() => false,
                joined = async {
                    refresh_task.as_mut().expect("checked").await
                }, if refresh_task.is_some() => {
                    refresh_task = None;
                    refresh_retry_at = match joined {
                        Ok(Some(delay)) => Some(Instant::now() + delay),
                        Ok(None) => None,
                        Err(_) => Some(Instant::now() + Duration::from_millis(4)),
                    };
                    false
                }
                _ = tokio::time::sleep(next_sleep) => false,
            };
            next_sleep = Duration::from_millis(100);
            if should_stop
                || crate::virtual_display::ConsoleGuard::closing()
                || !supervisor_state.is_running.load(Ordering::Relaxed)
            {
                break;
            }

            let active_sid_now = supervisor_state.session_id.load(Ordering::Acquire);
            capture_rate.store(
                if active_sid_now == 0 {
                    15
                } else {
                    supervisor_state
                        .congestion
                        .read()
                        .capture_fps(supervisor_state.target_fps.load(Ordering::Acquire))
                },
                Ordering::Release,
            );
            recorder.poll(
                &supervisor_state,
                active_sid_now,
                capture_rate.load(Ordering::Acquire),
            );
            let closed = capture_session
                .as_ref()
                .is_some_and(ScreenCaptureSession::is_closed);
            if closed {
                pause_capture();
            } else if capture_session.is_some() {
                capture_backoff.reset_if_stable(last_capture_started_at.elapsed());
            }
            let now = Instant::now();
            let waiting_for_idr = active_sid_now != 0
                && !closed
                && !capture_paused.load(Ordering::Acquire)
                && outgoing_supervisor.lock().is_waiting();
            let (retry_idr, idr_wait) = idr_retry.lock().poll_waiting(
                active_sid_now,
                waiting_for_idr,
                supervisor_state.force_keyframe.load(Ordering::Acquire),
                now,
            );
            if retry_idr {
                supervisor_state
                    .force_keyframe
                    .store(true, Ordering::Release);
            }
            if let Some(wait) = idr_wait {
                next_sleep = next_sleep.min(wait.max(Duration::from_millis(1)));
            }
            if active_sid_now != 0
                && !closed
                && supervisor_state.capture_primed.load(Ordering::Acquire)
                && !capture_paused.load(Ordering::Acquire)
                && (supervisor_state.force_keyframe.load(Ordering::Acquire)
                    || deferred.load(Ordering::Acquire))
            {
                let fps = supervisor_state.target_fps.load(Ordering::Relaxed);
                let wait = snapshot_refresh_wait(fps, last_capture_frame_at.lock().elapsed());
                let retry_wait = refresh_retry_at
                    .map(|deadline| deadline.saturating_duration_since(now))
                    .unwrap_or(Duration::ZERO);
                let required_wait = wait.max(retry_wait);
                if refresh_task.is_some() {
                    // Wait for the in-flight snapshot task without stalling supervisor events.
                } else if !required_wait.is_zero() {
                    next_sleep = next_sleep.min(required_wait.max(Duration::from_millis(1)));
                } else {
                    let settings = Settings {
                        codec: *supervisor_state.selected_codec.read(),
                        fps,
                        bitrate_kbps: video_budget(&supervisor_state),
                    };
                    let info = FrameInfo {
                        session_id: active_sid_now,
                        timestamp_us: stream_start_instant.elapsed().as_micros() as u64,
                        refresh: true,
                        settings,
                    };
                    let min_interval = snapshot_refresh_interval(fps);
                    let video_for_refresh = Arc::clone(&video);
                    let output_for_refresh = Arc::clone(&output_supervisor);
                    let state_for_refresh = Arc::clone(&supervisor_state);
                    let pending = deferred.clone();
                    let last_frame_at_for_refresh = Arc::clone(&last_capture_frame_at);
                    refresh_task = Some(tokio::task::spawn_blocking(move || {
                        let Some(mut slot) = video_for_refresh.try_lock() else {
                            return Some(Duration::from_millis(2));
                        };
                        if !slot.has_last_frame()
                            || state_for_refresh.session_id.load(Ordering::Acquire)
                                != info.session_id
                        {
                            return None;
                        }
                        // Recheck under the capture lock. A newer admitted frame
                        // supersedes the deferred one and must not be sent twice.
                        let elapsed = last_frame_at_for_refresh.lock().elapsed();
                        if elapsed < min_interval {
                            return Some(min_interval.saturating_sub(elapsed));
                        }
                        let refresh =
                            take_snapshot_request(&state_for_refresh.force_keyframe, &pending)?;
                        let info = FrameInfo {
                            refresh,
                            timestamp_us: stream_start_instant.elapsed().as_micros() as u64,
                            ..info
                        };
                        match slot.resubmit_last(info, &output_for_refresh) {
                            Ok(()) => {
                                *last_frame_at_for_refresh.lock() = Instant::now();
                                None
                            }
                            Err(error) => {
                                restore_snapshot_request(
                                    refresh,
                                    &error,
                                    &state_for_refresh.force_keyframe,
                                    &pending,
                                );
                                if !matches!(error, EncodeError::Busy) {
                                    tracing::warn!(%error, "static desktop refresh encode failed");
                                }
                                Some(Duration::from_millis(4))
                            }
                        }
                    }));
                }
            }
            if active_sid_now != 0 && last_wake_pulse.elapsed() >= Duration::from_secs(25) {
                // Сбрасываем таймеры сна и отключения экрана Windows на период активного стрима
                // (без ES_CONTINUOUS, чтобы не зависеть от миграции tokio-задачи между потоками).
                // SAFETY: Win32 SetThreadExecutionState with system/display required flags is thread-safe.
                unsafe {
                    windows::Win32::System::Power::SetThreadExecutionState(
                        windows::Win32::System::Power::ES_SYSTEM_REQUIRED
                            | windows::Win32::System::Power::ES_DISPLAY_REQUIRED,
                    );
                }
                last_wake_pulse = Instant::now();
            }
            if active_sid_now != 0 {
                timer.get_or_insert_with(|| core_transport::ScopedTimerPeriod::set(1));
            } else {
                timer.take();
            }
            if active_sid_now == 0 && !supervisor_state.reconnect_pending(Instant::now()) {
                idle_video(&video, &supervisor_state).await;
            }

            // 0. Приватный виртуальный дисплей: запрос от клиента или авто-восстановление при отключении/таймауте
            let (active_sid_now, lost, mut pending_privacy) = {
                let _guard = supervisor_state.session_lifecycle_lock.lock();
                let sid = supervisor_state.session_id.load(Ordering::Acquire);
                let pending = supervisor_state
                    .privacy_request
                    .lock()
                    .take()
                    .filter(|req| req.session_id == sid);
                (
                    sid,
                    supervisor_state.session_lost.load(Ordering::Acquire),
                    pending,
                )
            };
            let virtual_active = virtual_display.lock().is_virtual_active();
            if pending_privacy.is_none() {
                if let Some(req) = desktop.reconnect(active_sid_now) {
                    if !virtual_active {
                        pending_privacy = Some(req);
                    } else if !supervisor_state.restore_failed.load(Ordering::Acquire) {
                        desktop
                            .restore(supervisor_state.clone(), active_sid_now)
                            .await;
                    }
                }
            }
            if let Some(req) = pending_privacy {
                if virtual_active
                    && desktop.matches_display(req)
                    && !supervisor_state.restore_failed.load(Ordering::Acquire)
                    && supervisor_state.capture_primed.load(Ordering::Acquire)
                {
                    let (width, height) = supervisor_state.stream_size.read().fit((
                        supervisor_state.display_width.load(Ordering::Acquire),
                        supervisor_state.display_height.load(Ordering::Acquire),
                    ));
                    send_privacy_ack(
                        &supervisor_state,
                        &control_socket_ack,
                        req.session_id,
                        true,
                        width,
                        height,
                        None,
                    )
                    .await;
                    if supervisor_state.session_id.load(Ordering::Acquire) == req.session_id {
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::Release);
                        supervisor_state.keyframe_notify.notify_one();
                    }
                    pending_privacy = None;
                }
            }
            let now = Instant::now();
            let need_auto_restore = retry.due(now, active_sid_now, virtual_active)
                && !supervisor_state.reconnect_pending(now);

            if need_auto_restore {
                let still_idle = {
                    let _guard = supervisor_state.session_lifecycle_lock.lock();
                    if supervisor_state.idle_cleanup_due_locked(Instant::now()) {
                        capture_paused.store(true, Ordering::Release);
                        if supervisor_state
                            .capture_primed
                            .swap(false, Ordering::AcqRel)
                        {
                            supervisor_injector.release_all();
                        }
                        true
                    } else {
                        false
                    }
                };
                if !still_idle {
                    continue;
                }
                tracing::info!(
                    "Сессия клиента завершена при активном виртуальном дисплее — восстанавливаем физические мониторы..."
                );
                await_refresh(&mut refresh_task).await;
                refresh_retry_at = None;
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;
                tokio::time::sleep(Duration::from_millis(50)).await;

                if lost && self.config.minimize_on_privacy_loss {
                    desktop.hide(supervisor_state.clone()).await;
                }
                let vd_clone = Arc::clone(&virtual_display);
                let peer = supervisor_state.clone();
                let (skipped, result) = tokio::task::spawn_blocking(move || {
                    if peer.session_id.load(Ordering::Acquire) != 0 {
                        return (true, Ok(()));
                    }
                    (false, vd_clone.lock().disable_privacy_display())
                })
                .await
                .unwrap_or_else(|e| (false, Err(format!("spawn_blocking: {e}"))));
                let active = virtual_display.lock().is_virtual_active();
                if !skipped {
                    if let Err(err) = &result {
                        tracing::error!(%err, "physical display restore failed");
                    }
                    retry.publish(
                        &supervisor_state,
                        Instant::now(),
                        active,
                        result.is_err()
                            || (active && supervisor_state.restore_failed.load(Ordering::Acquire)),
                    );
                }
                let restored_mon = if active {
                    0
                } else {
                    resolve_physical_monitor_index(saved_physical_monitor).await
                };
                supervisor_state
                    .target_monitor_index
                    .store(restored_mon, Ordering::SeqCst);
                current_monitor = restored_mon;
                capture_backoff.reset();
                failed_switch = None;
                capture_paused.store(false, Ordering::SeqCst);

                let private_target = virtual_display.lock().active_target();
                match start_capture_after_topology_change(
                    restored_mon,
                    private_target,
                    !current_cursor,
                    capture_hooks.clone(),
                )
                .await
                {
                    Ok(sess) => {
                        supervisor_state.set_capture_backend(Some(sess.backend));
                        supervisor_state
                            .display_width
                            .store(sess.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(sess.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            restored_mon,
                            sess.width,
                            sess.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        capture_session = Some(sess);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Не удалось сразу перезапустить захват на физическом мониторе #{}: {:?}",
                            restored_mon, e
                        );
                        capture_dead = true;
                        next_capture_retry = Instant::now() + Duration::from_millis(500);
                    }
                }
            } else if let Some(req) = pending_privacy {
                if req.session_id == active_sid_now && active_sid_now != 0 {
                    let still_current = {
                        let _guard = supervisor_state.session_lifecycle_lock.lock();
                        if supervisor_state.session_id.load(Ordering::Acquire) == req.session_id {
                            capture_paused.store(true, Ordering::Release);
                            if supervisor_state
                                .capture_primed
                                .swap(false, Ordering::AcqRel)
                            {
                                supervisor_injector.release_all();
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if !still_current {
                        continue;
                    }
                    if req.enabled && !virtual_display.lock().is_virtual_active() {
                        saved_physical_monitor = current_monitor;
                    }

                    await_refresh(&mut refresh_task).await;
                    refresh_retry_at = None;
                    reset_video(&video).await;
                    stop_capture_blocking(capture_session.take()).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;

                    let vd_clone = Arc::clone(&virtual_display);
                    let switch_res = tokio::task::spawn_blocking(move || {
                        let mut mgr = vd_clone.lock();
                        if req.enabled {
                            mgr.enable_privacy_display(req.width, req.height, req.refresh_rate)
                                .map(|_| true)
                        } else {
                            mgr.disable_privacy_display().map(|_| false)
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("spawn_blocking failed: {e}")));

                    if switch_res.is_ok() {
                        desktop.switched(req);
                        desktop
                            .restore(supervisor_state.clone(), req.session_id)
                            .await;
                        supervisor_state
                            .restore_failed
                            .store(false, Ordering::Release);
                        retry = RestoreRetry::default();
                    }
                    let (target_mon, privacy_active, ack_error) = match switch_res {
                        Ok(true) => {
                            supervisor_state
                                .privacy_display_enabled
                                .store(true, Ordering::SeqCst);
                            (0u32, true, None)
                        }
                        Ok(false) => {
                            supervisor_state
                                .privacy_display_enabled
                                .store(false, Ordering::SeqCst);
                            let mon = resolve_physical_monitor_index(saved_physical_monitor).await;
                            (mon, false, None)
                        }
                        Err(err) => {
                            let still_virtual = virtual_display.lock().is_virtual_active();
                            supervisor_state
                                .privacy_display_enabled
                                .store(still_virtual, Ordering::SeqCst);
                            if !still_virtual {
                                desktop.switched(PrivacyDisplayRequest {
                                    enabled: false,
                                    ..req
                                });
                                desktop
                                    .restore(supervisor_state.clone(), req.session_id)
                                    .await;
                            }
                            let mon = if still_virtual {
                                0
                            } else {
                                resolve_physical_monitor_index(saved_physical_monitor).await
                            };
                            tracing::warn!("Ошибка переключения приватного дисплея: {}", err);
                            (mon, still_virtual, Some(err))
                        }
                    };

                    supervisor_state
                        .target_monitor_index
                        .store(target_mon, Ordering::SeqCst);
                    current_monitor = target_mon;
                    capture_backoff.reset();
                    failed_switch = None;
                    capture_paused.store(false, Ordering::SeqCst);

                    let private_target = virtual_display.lock().active_target();
                    match start_capture_after_topology_change(
                        target_mon,
                        private_target,
                        !current_cursor,
                        capture_hooks.clone(),
                    )
                    .await
                    {
                        Ok(new_session) => {
                            supervisor_state.set_capture_backend(Some(new_session.backend));
                            supervisor_state
                                .display_width
                                .store(new_session.width, Ordering::Relaxed);
                            supervisor_state
                                .display_height
                                .store(new_session.height, Ordering::Relaxed);
                            sync_injector_region_blocking(
                                &supervisor_injector,
                                target_mon,
                                new_session.width,
                                new_session.height,
                            )
                            .await;
                            capture_dead = false;
                            last_capture_started_at = Instant::now();
                            supervisor_state
                                .force_keyframe
                                .store(true, Ordering::SeqCst);
                            let (ack_w, ack_h) = supervisor_state
                                .stream_size
                                .read()
                                .fit((new_session.width, new_session.height));
                            send_privacy_ack(
                                &supervisor_state,
                                &control_socket_ack,
                                req.session_id,
                                privacy_active,
                                ack_w,
                                ack_h,
                                ack_error,
                            )
                            .await;
                            capture_session = Some(new_session);
                        }
                        Err(e) => {
                            tracing::error!(
                                "Не удалось запустить захват после переключения приватного дисплея: {:?}",
                                e
                            );
                            capture_dead = true;
                            next_capture_retry = Instant::now() + Duration::from_millis(500);
                            let cur_w = supervisor_state.display_width.load(Ordering::Relaxed);
                            let cur_h = supervisor_state.display_height.load(Ordering::Relaxed);
                            let err_msg =
                                ack_error.unwrap_or_else(|| format!("Ошибка захвата: {e:?}"));
                            send_privacy_ack(
                                &supervisor_state,
                                &control_socket_ack,
                                req.session_id,
                                privacy_active,
                                cur_w,
                                cur_h,
                                Some(err_msg),
                            )
                            .await;
                        }
                    }
                }
            }

            let private_target = virtual_display.lock().active_target();
            if closed
                && capture_session
                    .as_ref()
                    .is_some_and(ScreenCaptureSession::is_closed)
            {
                let alive_for = last_capture_started_at.elapsed();
                let was_wgc = capture_session
                    .as_ref()
                    .is_some_and(|s| s.backend == CaptureBackend::Wgc);
                let force_dxgi = was_wgc && alive_for < Duration::from_secs(3);
                tracing::warn!(
                    "Сессия захвата экрана закрыта (on_closed). Перезапуск на мониторе #{} (force_dxgi={})...",
                    current_monitor,
                    force_dxgi
                );

                pause_capture();
                await_refresh(&mut refresh_task).await;
                refresh_retry_at = None;
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                capture_paused.store(false, Ordering::SeqCst);

                let allow_immediate_dxgi = was_wgc && force_dxgi && capture_backoff.failures == 0;
                if !allow_immediate_dxgi {
                    let now = Instant::now();
                    let backoff_delay = capture_backoff.note_failure(alive_for);
                    let deadline = if !was_wgc {
                        dxgi_retry_deadline(last_capture_started_at, now)
                            .unwrap_or(now)
                            .max(now + backoff_delay)
                    } else {
                        now + backoff_delay
                    };
                    capture_dead = true;
                    next_capture_retry = deadline;
                    continue;
                }
                current_monitor = resolve_physical_monitor_index(current_monitor).await;
                supervisor_state
                    .target_monitor_index
                    .store(current_monitor, Ordering::Release);
                match start_capture_blocking(
                    current_monitor,
                    private_target,
                    !current_cursor,
                    force_dxgi,
                    capture_hooks.clone(),
                )
                .await
                {
                    Ok(restarted) => {
                        supervisor_state.set_capture_backend(Some(restarted.backend));
                        supervisor_state
                            .display_width
                            .store(restarted.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(restarted.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            current_monitor,
                            restarted.width,
                            restarted.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        last_capture_started_at = Instant::now();
                        capture_dead = false;
                        tracing::info!(
                            "Захват восстановлен после on_closed [{:?}, монитор #{}]: {}x{}",
                            restarted.backend,
                            current_monitor,
                            restarted.width,
                            restarted.height
                        );
                        capture_session = Some(restarted);
                    }
                    Err(e) => {
                        tracing::error!(
                            "Не удалось перезапустить захват после on_closed: {:?}. Запланирована повторная попытка.",
                            e
                        );
                        capture_dead = true;
                        next_capture_retry = Instant::now() + capture_backoff.note_open_failure();
                    }
                }
            }

            // 2. Динамическое переключение монитора или режима курсора
            let target_monitor = supervisor_state
                .target_monitor_index
                .load(Ordering::Relaxed);
            let target_cursor = supervisor_state
                .local_cursor_enabled
                .load(Ordering::Relaxed);

            if private_target.is_some() && capture_dead && Instant::now() < next_capture_retry {
                continue;
            }
            if target_monitor != current_monitor || target_cursor != current_cursor {
                if should_skip_failed_switch(
                    failed_switch,
                    target_monitor,
                    target_cursor,
                    Instant::now(),
                ) {
                    continue;
                }
                tracing::info!(
                    "Динамическое переключение источника захвата: монитор #{} -> #{}, аппаратный курсор клиента: {} -> {}",
                    current_monitor, target_monitor, current_cursor, target_cursor
                );
                // Сначала приостанавливаем обработку кадров и сбрасываем кодировщик, пока D3D11 устройство и
                // текстуры активной сессии захвата ещё живы (иначе nvEncUnregisterResource попадёт на освобождённые ресурсы)
                pause_capture();
                await_refresh(&mut refresh_task).await;
                refresh_retry_at = None;
                reset_video(&video).await;
                stop_capture_blocking(capture_session.take()).await;

                // Даем 50 мс для полного завершения потока WGC и освобождения ресурсов GPU
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Проверяем актуальный целевой монитор после паузы (на случай серии нажатий)
                let target_monitor = supervisor_state
                    .target_monitor_index
                    .load(Ordering::Relaxed);
                let target_cursor = supervisor_state
                    .local_cursor_enabled
                    .load(Ordering::Relaxed);

                capture_paused.store(false, Ordering::SeqCst);
                match start_capture_blocking(
                    target_monitor,
                    private_target,
                    !target_cursor,
                    false,
                    capture_hooks.clone(),
                )
                .await
                {
                    Ok(new_session) => {
                        supervisor_state.set_capture_backend(Some(new_session.backend));
                        supervisor_state
                            .display_width
                            .store(new_session.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(new_session.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            target_monitor,
                            new_session.width,
                            new_session.height,
                        )
                        .await;
                        current_monitor = target_monitor;
                        current_cursor = target_cursor;
                        failed_switch = None;
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        tracing::info!(
                            "Захват успешно переключен на монитор #{} [{:?}]: {}x{}",
                            target_monitor,
                            new_session.backend,
                            new_session.width,
                            new_session.height
                        );

                        // Отправляем подтверждение клиенту о новом мониторе и его разрешении на control endpoint
                        let client_target = *supervisor_state.client_control_endpoint.read();
                        if let Some(target_addr) = client_target {
                            let active_sid = supervisor_state.session_id.load(Ordering::Relaxed);
                            let (width, height) = supervisor_state
                                .stream_size
                                .read()
                                .fit((new_session.width, new_session.height));
                            let ack = ControlMessage::SwitchMonitorAck {
                                session_id: active_sid,
                                monitor_index: target_monitor,
                                width,
                                height,
                            };
                            if let Ok(ack_pkt) = ack.to_packet() {
                                let _ = control_socket_ack
                                    .send_session(active_sid, &ack_pkt, target_addr)
                                    .await;
                            }
                        }

                        capture_session = Some(new_session);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Не удалось переключить захват (монитор #{}, аппаратный курсор: {}): {:?}. Возврат к монитору #{} (аппаратный курсор: {})",
                            target_monitor,
                            target_cursor,
                            e,
                            current_monitor,
                            current_cursor
                        );
                        rollback_capture_target(
                            &supervisor_state,
                            target_monitor,
                            target_cursor,
                            current_monitor,
                            current_cursor,
                        );
                        failed_switch = Some((
                            target_monitor,
                            target_cursor,
                            Instant::now() + Duration::from_millis(500),
                        ));
                        match start_capture_blocking(
                            current_monitor,
                            private_target,
                            !current_cursor,
                            false,
                            capture_hooks.clone(),
                        )
                        .await
                        {
                            Ok(fallback_session) => {
                                supervisor_state
                                    .set_capture_backend(Some(fallback_session.backend));
                                supervisor_state
                                    .display_width
                                    .store(fallback_session.width, Ordering::Relaxed);
                                supervisor_state
                                    .display_height
                                    .store(fallback_session.height, Ordering::Relaxed);
                                sync_injector_region_blocking(
                                    &supervisor_injector,
                                    current_monitor,
                                    fallback_session.width,
                                    fallback_session.height,
                                )
                                .await;
                                supervisor_state
                                    .force_keyframe
                                    .store(true, Ordering::SeqCst);
                                capture_dead = false;
                                last_capture_started_at = Instant::now();
                                capture_session = Some(fallback_session);
                            }
                            Err(fallback_err) => {
                                tracing::error!(
                                    "Сбой возврата захвата на монитор #{}: {:?}. Включён режим периодического восстановления.",
                                    current_monitor,
                                    fallback_err
                                );
                                capture_dead = true;
                                next_capture_retry =
                                    Instant::now() + capture_backoff.note_open_failure();
                                capture_session = None;
                            }
                        }
                    }
                }
            } else if capture_dead && Instant::now() >= next_capture_retry {
                current_monitor = resolve_physical_monitor_index(current_monitor).await;
                supervisor_state
                    .target_monitor_index
                    .store(current_monitor, Ordering::Release);
                match start_capture_blocking(
                    current_monitor,
                    private_target,
                    !current_cursor,
                    false,
                    capture_hooks.clone(),
                )
                .await
                {
                    Ok(recovered) => {
                        supervisor_state.set_capture_backend(Some(recovered.backend));
                        supervisor_state
                            .display_width
                            .store(recovered.width, Ordering::Relaxed);
                        supervisor_state
                            .display_height
                            .store(recovered.height, Ordering::Relaxed);
                        sync_injector_region_blocking(
                            &supervisor_injector,
                            current_monitor,
                            recovered.width,
                            recovered.height,
                        )
                        .await;
                        supervisor_state
                            .force_keyframe
                            .store(true, Ordering::SeqCst);
                        capture_dead = false;
                        last_capture_started_at = Instant::now();
                        tracing::info!(
                            "Захват экрана восстановлен после сбоя [{:?}, монитор #{}]: {}x{}",
                            recovered.backend,
                            current_monitor,
                            recovered.width,
                            recovered.height
                        );
                        capture_session = Some(recovered);
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Повторная попытка восстановления захвата (монитор #{}) не удалась: {:?}",
                            current_monitor,
                            e
                        );
                        next_capture_retry = Instant::now() + capture_backoff.note_open_failure();
                    }
                }
            }
        }

        self.state.is_running.store(false, Ordering::SeqCst);
        self.state.set_capture_backend(None);
        self.state.cursor_notify.notify_one();
        if let Some((sid, addr)) = retire_for_shutdown(&self.state) {
            let notice = ControlMessage::Disconnect {
                session_id: sid,
                reason: "host_stopped".into(),
            };
            if let Ok(packet) = notice.to_packet() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(100),
                    control_socket_ack.send_session(sid, &packet, addr),
                )
                .await;
            }
        }
        control_socket_ack.clear_active();
        control_socket_ack.clear_confirmed();
        self.input_injector.release_all();
        // Явный порядок остановки: сначала запрещаем создание новых сессий кодирования и уничтожаем
        // текущий кодировщик ДО остановки capture_session (чтобы не зависеть от обратного порядка Drop).
        capture_paused.store(true, Ordering::SeqCst);
        await_refresh(&mut refresh_task).await;
        reset_video(&video).await;
        stop_capture_blocking(capture_session.take()).await;
        if virtual_display.lock().is_virtual_active() {
            let vd_shutdown = Arc::clone(&virtual_display);
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(err) = vd_shutdown.lock().disable_privacy_display() {
                    tracing::error!(
                        "Ошибка восстановления физических мониторов при остановке сервера: {}",
                        err
                    );
                }
            })
            .await;
        }
        let active = virtual_display.lock().is_virtual_active();
        retry.publish(&self.state, Instant::now(), active, active);
        // Освобождаем последний отправитель video-sender канала (on_frame + sender_tx) до join.
        drop(on_frame);
        drop(sender_tx);
        shutdown_tasks_and_threads(
            [
                stun_task,
                discovery_task,
                control_task,
                watchdog_task,
                cursor_task,
            ],
            audio_capture,
            [hole_punch_thread, video_sender_thread, nack_thread],
        )
        .await;
        self.input_injector.release_all();
        drop(paced_sender);
        drop(control_socket_ack);
        drop(control_socket);
        drop(video_socket);
        tracing::info!("Сервер Remote-Ward успешно остановлен.");

        Ok(())
    }
}

async fn await_refresh(task: &mut Option<tokio::task::JoinHandle<Option<Duration>>>) {
    if let Some(handle) = task.take() {
        let _ = handle.await;
    }
}

async fn idle_video(video: &Arc<Mutex<Pipeline>>, state: &Arc<ServerState>) {
    let retired = {
        let Some(mut slot) = video.try_lock() else {
            return;
        };
        let Some(_guard) = state.session_lifecycle_lock.try_lock() else {
            return;
        };
        if !state.idle_cleanup_due_locked(Instant::now()) || slot.codec().is_none() {
            return;
        }
        slot.idle_take()
    };
    let Some(retired) = retired else {
        return;
    };
    if let Err(e) = tokio::task::spawn_blocking(move || {
        drop(retired);
    })
    .await
    {
        tracing::error!(%e, "encoder idle");
    }
}

async fn reset_video(video: &Arc<Mutex<Pipeline>>) {
    let video = video.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || video.lock().reset()).await {
        tracing::error!(%e,"encoder reset");
    }
}

pub(super) fn video_budget(state: &ServerState) -> u32 {
    let (sid, kbps) = *state.clipboard_rate.lock();
    let wire =
        media_budget(state).saturating_sub(if sid == state.session_id.load(Ordering::Acquire) {
            kbps
        } else {
            0
        });
    super::video_payload_kbps(wire, state.target_fps.load(Ordering::Relaxed))
}

pub(super) fn media_budget(state: &ServerState) -> u32 {
    let audio = crate::audio::reserve_kbps(state.host_audio_enabled.load(Ordering::Relaxed), false);
    state
        .target_bitrate_kbps
        .load(Ordering::Relaxed)
        .saturating_sub(audio)
        .max(1)
}

async fn resolve_physical_monitor_index(preferred: u32) -> u32 {
    let count = tokio::task::spawn_blocking(ScreenCaptureSession::enumerate_monitors)
        .await
        .ok()
        .and_then(|res| res.ok())
        .map(|list| list.len() as u32)
        .unwrap_or(1)
        .max(1);
    preferred % count
}

fn spawn_cursor_sender(
    state: Arc<ServerState>,
    socket: Arc<core_transport::secure::Control>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while state.is_running.load(Ordering::Acquire) {
            let active_sid = state.session_id.load(Ordering::Acquire);
            if active_sid != 0
                && state.cursor_cap_session.load(Ordering::Acquire) == active_sid
                && !state.local_cursor_enabled.load(Ordering::Acquire)
            {
                let hide_msg = state.cursor_stream.lock().take_hide(active_sid);
                if let Some(hide_msg) = hide_msg {
                    let addr = *state.client_control_endpoint.read();
                    if let (Some(addr), Ok(pkt)) = (addr, hide_msg.to_packet()) {
                        let _ = socket.send_session(active_sid, &pkt, addr).await;
                    }
                    continue;
                }
            }

            let wait_delay = if state.cursor_eligible(active_sid) {
                let pending_shape = state.cursor_stream.lock().take_pending_shape(active_sid);
                if let Some(shape) = pending_shape {
                    let shape_id = shape.shape_id;
                    let compressed = compress_cursor_shape(active_sid, &shape);
                    let Some(shape_msg) = compressed else {
                        tracing::debug!(
                            session_id = active_sid,
                            shape_id,
                            width = shape.width,
                            height = shape.height,
                            "cursor shape exceeds packet budget; falling back to baked cursor"
                        );
                        state.trigger_cursor_fallback_baked(active_sid);
                        continue;
                    };
                    if !state.cursor_eligible(active_sid) {
                        continue;
                    }
                    let Some(addr) = *state.client_control_endpoint.read() else {
                        continue;
                    };
                    if let Ok(pkt) = shape_msg.to_packet() {
                        if socket.send_session(active_sid, &pkt, addr).await.is_ok() {
                            let _guard = state.session_lifecycle_lock.lock();
                            if state.cursor_eligible(active_sid) {
                                state
                                    .cursor_stream
                                    .lock()
                                    .commit_shape_sent(active_sid, shape_id);
                            }
                        }
                    }
                    continue;
                }

                let now = Instant::now();
                let (state_msg, next_wait) = state
                    .cursor_stream
                    .lock()
                    .take_pending_state(active_sid, now);
                if let Some(msg) = state_msg {
                    if !state.cursor_eligible(active_sid) {
                        continue;
                    }
                    let Some(addr) = *state.client_control_endpoint.read() else {
                        continue;
                    };
                    if let Ok(pkt) = msg.to_packet() {
                        if socket.send_session(active_sid, &pkt, addr).await.is_ok() {
                            if let ControlMessage::CursorState { x, y, visible, .. } = msg {
                                let _guard = state.session_lifecycle_lock.lock();
                                if state.cursor_eligible(active_sid) {
                                    state
                                        .cursor_stream
                                        .lock()
                                        .commit_state_sent(active_sid, x, y, visible, now);
                                }
                            }
                        }
                    }
                    continue;
                }
                next_wait
            } else {
                None
            };

            if let Some(delay) = wait_delay {
                tokio::select! {
                    biased;
                    _ = state.cursor_notify.notified() => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                state.cursor_notify.notified().await;
            }
        }
    })
}

#[derive(Clone)]
struct CaptureHooks {
    target_fps: Arc<AtomicU32>,
    on_frame: FrameCallback,
    separate_cursor: Arc<AtomicBool>,
    cursor_callback: host_capture::CursorUpdateCallback,
}

async fn start_capture_after_topology_change(
    monitor_index: u32,
    private_target: Option<VirtualOutputId>,
    with_cursor: bool,
    hooks: CaptureHooks,
) -> Result<ScreenCaptureSession, host_capture::CaptureError> {
    let mut last_err = None;
    for attempt in 0..6 {
        match start_capture_blocking(
            monitor_index,
            private_target,
            with_cursor,
            false,
            hooks.clone(),
        )
        .await
        {
            Ok(sess) => return Ok(sess),
            Err(err) => {
                last_err = Some(err);
                if attempt < 5 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }
    }
    Err(last_err.expect("at least one attempt ran"))
}

async fn send_privacy_ack(
    state: &ServerState,
    socket: &core_transport::secure::Control,
    session_id: u64,
    enabled: bool,
    width: u32,
    height: u32,
    error: Option<String>,
) {
    let Some(target_addr) = *state.client_control_endpoint.read() else {
        return;
    };
    let ack = ControlMessage::PrivacyDisplayAck {
        session_id,
        enabled,
        width,
        height,
        error,
    };
    if let Ok(pkt) = ack.to_packet() {
        let _ = socket.send_session(session_id, &pkt, target_addr).await;
    }
}

async fn start_capture_blocking(
    monitor_index: u32,
    private_target: Option<VirtualOutputId>,
    with_cursor: bool,
    force_dxgi: bool,
    hooks: CaptureHooks,
) -> Result<ScreenCaptureSession, host_capture::CaptureError> {
    tokio::task::spawn_blocking(move || match private_target {
        Some(target) => {
            let cursor_ready = Arc::new(AtomicBool::new(false));
            let cursor_gate = Arc::clone(&cursor_ready);
            let cursor_callback = hooks.cursor_callback;
            let gated_cursor: host_capture::CursorUpdateCallback = Arc::new(move |update| {
                if cursor_gate.load(Ordering::Acquire) {
                    cursor_callback(update);
                }
            });
            let open = |callback| {
                ScreenCaptureSession::start_timed_with_cursor(
                    monitor_index as usize,
                    with_cursor,
                    force_dxgi,
                    Some(hooks.target_fps),
                    callback,
                    Some(hooks.separate_cursor),
                    Some(gated_cursor),
                )
            };
            let session = open_private_capture(
                || target.verify_capture(monitor_index),
                open,
                hooks.on_frame,
            )?;
            cursor_ready.store(true, Ordering::Release);
            Ok(session)
        }
        None => ScreenCaptureSession::start_timed_with_cursor(
            monitor_index as usize,
            with_cursor,
            force_dxgi,
            Some(hooks.target_fps),
            hooks.on_frame,
            Some(hooks.separate_cursor),
            Some(hooks.cursor_callback),
        ),
    })
    .await
    .map_err(|e| {
        host_capture::CaptureError::InitializationFailed(format!("spawn_blocking failed: {e}"))
    })?
}

fn open_private_capture<T>(
    mut verify: impl FnMut() -> Result<(), String>,
    open: impl FnOnce(FrameCallback) -> Result<T, host_capture::CaptureError>,
    on_frame: FrameCallback,
) -> Result<T, host_capture::CaptureError> {
    verify().map_err(host_capture::CaptureError::InitializationFailed)?;
    let ready = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&ready);
    let session = open(Arc::new(
        move |texture, device, width, height, backend, time| {
            if !gate.load(Ordering::Acquire) {
                return Ok(());
            }
            on_frame(texture, device, width, height, backend, time)
        },
    ))?;
    verify().map_err(host_capture::CaptureError::InitializationFailed)?;
    ready.store(true, Ordering::Release);
    Ok(session)
}

#[test]
fn private_capture_suppresses_frames_until_topology_is_rechecked() {
    let frame = |callback: &FrameCallback| {
        callback(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            2,
            2,
            CaptureBackend::Wgc,
            host_capture::FrameTime::Wgc(0),
        )
        .unwrap()
    };
    for fail_at in [1, 2, 3] {
        let mut checks = 0;
        let seen = Arc::new(AtomicBool::new(false));
        let output = Arc::clone(&seen);
        let result = open_private_capture(
            || {
                checks += 1;
                if checks == fail_at {
                    Err("topology changed".into())
                } else {
                    Ok(())
                }
            },
            |callback| {
                frame(&callback);
                Ok(callback)
            },
            Arc::new(move |_, _, _, _, _, _| {
                output.store(true, Ordering::Release);
                Ok(())
            }),
        );
        assert!(!seen.load(Ordering::Acquire));
        assert_eq!(result.is_ok(), fail_at == 3);
        if let Ok(callback) = result {
            frame(&callback);
            assert!(seen.load(Ordering::Acquire));
        }
    }
}

async fn stop_capture_blocking(session: Option<ScreenCaptureSession>) {
    if let Some(mut sess) = session {
        let _ = tokio::task::spawn_blocking(move || {
            sess.stop();
        })
        .await;
    }
}

pub(super) async fn sync_injector_region_blocking(
    injector: &Arc<WindowsInputInjector>,
    monitor_index: u32,
    fallback_w: u32,
    fallback_h: u32,
) {
    let inj = Arc::clone(injector);
    let _ = tokio::task::spawn_blocking(move || {
        sync_injector_region(&inj, monitor_index, fallback_w, fallback_h);
    })
    .await;
}

async fn shutdown_tasks_and_threads<const T: usize, const H: usize>(
    tasks: [tokio::task::JoinHandle<()>; T],
    audio_capture: Option<crate::audio_capture::WasapiAudioCapture>,
    threads: [std::thread::JoinHandle<()>; H],
) {
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let _ = tokio::task::spawn_blocking(move || {
        drop(audio_capture);
        for handle in threads {
            let _ = handle.join();
        }
    })
    .await;
}

fn sync_injector_region(
    injector: &WindowsInputInjector,
    monitor_index: u32,
    fallback_w: u32,
    fallback_h: u32,
) {
    if let Some((ox, oy, w, h)) = ScreenCaptureSession::monitor_region(monitor_index as usize) {
        injector.update_region(ox, oy, w, h);
    } else {
        injector.update_region(0, 0, fallback_w, fallback_h);
    }
}
