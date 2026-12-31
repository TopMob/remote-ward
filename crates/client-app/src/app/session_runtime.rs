use super::*;

const MOUSE_MOVE_INTERVAL: Duration = Duration::from_millis(4);

struct StartupRefresh {
    started: Option<Instant>,
    last_request: Option<Instant>,
}

impl StartupRefresh {
    fn new(now: Instant) -> Self {
        Self {
            started: Some(now),
            last_request: None,
        }
    }

    fn request(
        &mut self,
        now: Instant,
        waiting: bool,
        loss: bool,
    ) -> Option<core_protocol::KeyframeReason> {
        use core_protocol::KeyframeReason;
        if !waiting
            || self
                .started
                .is_some_and(|start| now.duration_since(start) >= health::PING_INTERVAL)
        {
            self.started = None;
        }
        let Some(start) = self.started else {
            return loss.then_some(KeyframeReason::PacketLoss);
        };
        let interval = health::PING_INTERVAL / 3;
        let due = match self.last_request {
            Some(sent) => now.duration_since(sent) >= interval,
            None => loss || now.duration_since(start) >= interval,
        };
        if !due {
            return None;
        }
        self.last_request = Some(now);
        Some(KeyframeReason::Startup)
    }
}

#[test]
fn missing_first_idr_retries_even_without_more_packets_and_stops_on_delivery() {
    use core_protocol::KeyframeReason;
    let start = Instant::now();
    let mut startup = StartupRefresh::new(start);
    let mut order = DecodeOrder::default();
    let interval = health::PING_INTERVAL / 3;
    assert_eq!(startup.request(start, true, false), None);
    for i in [1, 2] {
        let at = start + interval * i;
        assert_eq!(
            startup.request(at, order.last.is_none(), false),
            Some(KeyframeReason::Startup)
        );
        assert_eq!(startup.request(at, true, true), None);
    }
    let at = start + interval * 2;
    assert!(!order.receive(
        core_transport::ReassembledFrame {
            frame_id: 3,
            is_keyframe: true,
            ..Default::default()
        },
        at,
        |_| false
    ));
    assert_eq!(startup.request(at, order.last.is_none(), false), None);
    assert_eq!(
        startup.request(at, true, true),
        Some(KeyframeReason::PacketLoss)
    );
    let mut startup = StartupRefresh::new(start);
    assert_eq!(
        startup.request(start, true, true),
        Some(KeyframeReason::Startup)
    );
    assert_eq!(
        startup.request(start + health::PING_INTERVAL, true, false),
        None
    );
}

#[inline]
fn is_move_event(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::MouseMoveRelative { .. } | InputEvent::MouseMoveAbsolute { .. }
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingMove {
    Relative { dx: i32, dy: i32 },
    Absolute { x: u32, y: u32 },
}

impl PendingMove {
    fn from_event(event: InputEvent) -> Option<Self> {
        match event {
            InputEvent::MouseMoveRelative { dx, dy } if dx != 0 || dy != 0 => {
                Some(Self::Relative { dx, dy })
            }
            InputEvent::MouseMoveAbsolute { x, y } => Some(Self::Absolute { x, y }),
            _ => None,
        }
    }

    fn into_event(self) -> InputEvent {
        match self {
            Self::Relative { dx, dy } => InputEvent::MouseMoveRelative { dx, dy },
            Self::Absolute { x, y } => InputEvent::MouseMoveAbsolute { x, y },
        }
    }
}

struct MoveCoalescer {
    interval: Duration,
    last_sent: Option<Instant>,
    pending: Option<(Option<Instant>, PendingMove)>,
}

impl MoveCoalescer {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sent: None,
            pending: None,
        }
    }

    fn clear(&mut self) {
        self.pending = None;
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|_| {
            self.last_sent
                .map_or_else(Instant::now, |t| t + self.interval)
        })
    }

    fn push_move(
        &mut self,
        queued: Option<Instant>,
        event: InputEvent,
        now: Instant,
    ) -> Option<TimedInput> {
        let next = PendingMove::from_event(event)?;
        let flushed = match (self.pending.take(), next) {
            (
                Some((first_at, PendingMove::Relative { dx: cx, dy: cy })),
                PendingMove::Relative { dx, dy },
            ) => {
                let sum_x = cx.saturating_add(dx);
                let sum_y = cy.saturating_add(dy);
                if sum_x != 0 || sum_y != 0 {
                    self.pending = Some((
                        first_at.or(queued),
                        PendingMove::Relative {
                            dx: sum_x,
                            dy: sum_y,
                        },
                    ));
                }
                None
            }
            (Some((first_at, PendingMove::Absolute { .. })), PendingMove::Absolute { x, y }) => {
                self.pending = Some((first_at.or(queued), PendingMove::Absolute { x, y }));
                None
            }
            (Some(prev), new_move) => {
                self.pending = Some((queued, new_move));
                self.last_sent = Some(now);
                Some((prev.0, prev.1.into_event()))
            }
            (None, new_move) => {
                self.pending = Some((queued, new_move));
                None
            }
        };
        flushed.or_else(|| self.take_if_due(now))
    }

    fn take_if_due(&mut self, now: Instant) -> Option<TimedInput> {
        if self.pending.is_some()
            && self
                .last_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= self.interval)
        {
            self.last_sent = Some(now);
            self.pending.take().map(|(q, m)| (q, m.into_event()))
        } else {
            None
        }
    }

    fn flush(&mut self, now: Instant) -> Option<TimedInput> {
        if self.pending.is_some() {
            self.last_sent = Some(now);
            self.pending.take().map(|(q, m)| (q, m.into_event()))
        } else {
            None
        }
    }
}

#[test]
fn move_coalescer_sums_1khz_relative_and_flushes_before_discrete() {
    let base = Instant::now();
    let mut coalescer = MoveCoalescer::new(Duration::from_millis(4));
    let mut sent = Vec::new();
    for i in 0..1000u64 {
        let now = base + Duration::from_millis(i);
        if let Some(ev) = coalescer.push_move(
            Some(now),
            InputEvent::MouseMoveRelative { dx: 1, dy: -2 },
            now,
        ) {
            sent.push(ev.1);
        }
    }
    if let Some(ev) = coalescer.flush(base + Duration::from_secs(1)) {
        sent.push(ev.1);
    }
    assert!(sent.len() <= 251);
    let total = sent.iter().fold((0i32, 0i32), |(sx, sy), ev| match ev {
        InputEvent::MouseMoveRelative { dx, dy } => (sx + dx, sy + dy),
        _ => panic!("unexpected event"),
    });
    assert_eq!(total, (1000, -2000));

    let t = base + Duration::from_secs(2);
    assert!(matches!(
        coalescer.push_move(None, InputEvent::MouseMoveAbsolute { x: 10, y: 20 }, t),
        Some((_, InputEvent::MouseMoveAbsolute { x: 10, y: 20 }))
    ));
    assert!(coalescer
        .push_move(
            None,
            InputEvent::MouseMoveAbsolute { x: 15, y: 25 },
            t + Duration::from_millis(1)
        )
        .is_none());
    assert!(coalescer
        .push_move(
            None,
            InputEvent::MouseMoveAbsolute { x: 30, y: 40 },
            t + Duration::from_millis(2)
        )
        .is_none());
    assert_eq!(
        coalescer.flush(t + Duration::from_millis(3)).unwrap().1,
        InputEvent::MouseMoveAbsolute { x: 30, y: 40 }
    );
}

#[test]
fn move_coalescer_preserves_order_across_kind_switches_and_cancels_zero_sum() {
    let base = Instant::now();
    let mut coalescer = MoveCoalescer::new(Duration::from_millis(4));
    assert!(matches!(
        coalescer.push_move(None, InputEvent::MouseMoveRelative { dx: 5, dy: 0 }, base),
        Some((_, InputEvent::MouseMoveRelative { dx: 5, dy: 0 }))
    ));
    let t1 = base + Duration::from_millis(1);
    assert!(coalescer
        .push_move(None, InputEvent::MouseMoveRelative { dx: 3, dy: -1 }, t1)
        .is_none());
    assert!(coalescer
        .push_move(None, InputEvent::MouseMoveRelative { dx: -3, dy: 1 }, t1)
        .is_none());
    assert!(coalescer.deadline().is_none());
    assert!(coalescer
        .push_move(None, InputEvent::MouseMoveRelative { dx: 7, dy: 2 }, t1)
        .is_none());
    let switched = coalescer
        .push_move(None, InputEvent::MouseMoveAbsolute { x: 99, y: 88 }, t1)
        .unwrap();
    assert_eq!(switched.1, InputEvent::MouseMoveRelative { dx: 7, dy: 2 });
    assert_eq!(
        coalescer.flush(t1 + Duration::from_millis(1)).unwrap().1,
        InputEvent::MouseMoveAbsolute { x: 99, y: 88 }
    );
}

#[derive(Default)]
struct SentNacks {
    requests: u32,
    indices: u32,
}

fn client_stats(
    session_id: u64,
    sample: &crate::launcher::NetworkSample,
    rtt_us: u32,
    decode_latency_us: u32,
    loss: f32,
) -> ControlMessage {
    ControlMessage::ClientStats {
        session_id,
        rtt_us,
        jitter_us: (sample.jitter_ms * 1000.).round() as u32,
        decode_latency_us,
        render_latency_us: sample.render_us,
        packet_loss_rate: loss,
        nack_sent_count: sample.repaired.min(u32::MAX as u64) as u32,
    }
}

fn smooth_rtt_us(prev: u32, rtt: u32) -> u32 {
    if prev == 0 {
        rtt
    } else {
        ((u64::from(prev) * 3 + u64::from(rtt)) / 4) as u32
    }
}

#[test]
fn smooth_rtt_us_divides_before_casting_to_u32() {
    assert_eq!(smooth_rtt_us(0, 5_000), 5_000);
    assert_eq!(smooth_rtt_us(12_000, 20_000), 14_000);
    assert_eq!(smooth_rtt_us(2_000_000_000, 1_000_000_000), 1_750_000_000);
    assert_eq!(smooth_rtt_us(u32::MAX, u32::MAX), u32::MAX);
}

#[test]
fn v2_feedback_reports_recovered_fragments_and_only_fresh_rtt() {
    let start = Instant::now();
    let mut hb = Heartbeat::new(start);
    let (seq, stamp) = hb.ping(start);
    let now = start + Duration::from_millis(5);
    hb.pong(seq, stamp, now).unwrap();
    let sample = crate::launcher::NetworkSample {
        repaired: 3,
        nacks: 17,
        ..Default::default()
    };
    let wire = client_stats(7, &sample, hb.take_feedback(now), 0, 0.)
        .to_packet()
        .unwrap();
    assert_eq!(wire.len(), 37);
    assert_eq!(&wire[..5], &[1, 5, 0, 0, 0]);
    assert!(matches!(
        ControlMessage::from_packet(&wire).unwrap(),
        ControlMessage::ClientStats {
            nack_sent_count: 3,
            rtt_us: 5000,
            ..
        }
    ));
    assert_eq!(hb.take_feedback(now), 0);
    let (seq, stamp) = hb.ping(now);
    hb.pong(seq, stamp, now + Duration::from_millis(1)).unwrap();
    assert_eq!(hb.take_feedback(now + Duration::from_secs(2)), 0);
}

#[derive(Default)]
struct MediaReads {
    video_bytes: u64,
    audio_bytes: u64,
    audio_packets: u32,
    audio_gap_ms: u32,
    assembled: u32,
    accepted: u64,
    invalid: u64,
    socket_errors: u64,
}

#[cfg(test)]
mod media_stress;

impl MediaReads {
    fn audio(&mut self, wire_len: usize, previous: &mut Option<Instant>, now: Instant) {
        self.audio_bytes += wire_len as u64;
        self.audio_packets += 1;
        if let Some(last) = previous.replace(now) {
            let gap = now.duration_since(last).as_millis().min(u32::MAX as u128) as u32;
            self.audio_gap_ms = self.audio_gap_ms.max(gap);
        }
    }

    fn rates(&self, elapsed: Duration) -> (u32, u32) {
        (
            kbps_for_bytes(self.video_bytes, elapsed),
            kbps_for_bytes(self.audio_bytes, elapsed),
        )
    }

    fn needs_backoff(&mut self, kind: std::io::ErrorKind) -> bool {
        use std::io::ErrorKind;
        match kind {
            ErrorKind::InvalidData => self.invalid += 1,
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {}
            _ => {
                self.socket_errors += 1;
                return true;
            }
        }
        false
    }
}

#[test]
fn incomplete_video_and_audio_have_independent_receive_rates() {
    let reads = MediaReads {
        video_bytes: 250_000,
        audio_bytes: 50_000,
        ..Default::default()
    };
    let elapsed = Duration::from_secs(2);
    assert_eq!(reads.rates(elapsed), (1000, 200));
    assert_eq!(reads.assembled, 0);
    assert_eq!(ReceiveWindow::default().take_kbps(elapsed), 0);
    let mut previous = None;
    let now = Instant::now();
    let mut window = MediaReads::default();
    window.audio(128, &mut previous, now);
    let mut window = MediaReads::default();
    window.audio(160, &mut previous, now + Duration::from_millis(46));
    window.audio(128, &mut previous, now + Duration::from_millis(55));
    assert_eq!(
        (
            window.audio_gap_ms,
            window.audio_packets,
            window.audio_bytes
        ),
        (46, 2, 288)
    );
}

#[test]
fn rejected_datagrams_do_not_delay_the_next_read() {
    use std::io::ErrorKind;
    let mut reads = MediaReads::default();
    for _ in 0..5000 {
        assert!(!reads.needs_backoff(ErrorKind::InvalidData));
    }
    for kind in [
        ErrorKind::WouldBlock,
        ErrorKind::TimedOut,
        ErrorKind::Interrupted,
    ] {
        assert!(!reads.needs_backoff(kind));
    }
    assert!(reads.needs_backoff(ErrorKind::ConnectionReset));
    assert_eq!((reads.invalid, reads.socket_errors), (5000, 1));
}

pub(super) fn create_mft_decoder(
    width: u32,
    height: u32,
    codec: VideoCodec,
    fps: u32,
    d3d11_device: Option<&ID3D11Device>,
) -> Option<MftVideoDecoder> {
    let res = MftVideoDecoder::new_with_device(width, height, codec, d3d11_device.cloned())
        .or_else(|err| {
            if d3d11_device.is_some() {
                tracing::warn!(
                    "Не удалось инициализировать MFT с D3D11Device ({:?}), переключаемся на CPU...",
                    err
                );
                MftVideoDecoder::new_with_device(width, height, codec, None)
            } else {
                Err(err)
            }
        });
    match res {
        Ok(mut dec) => {
            dec.set_fps(fps);
            Some(dec)
        }
        Err(err) => {
            tracing::warn!("Не удалось инициализировать MftVideoDecoder: {:?}", err);
            None
        }
    }
}

pub(super) fn dispatch_decoded_output(
    output: DecodedFrameOutput,
    buffer: Vec<u8>,
    frame_queue: &DecodedFrameQueue,
    buf_pool_tx: &crossbeam_channel::Sender<Vec<u8>>,
    recovery_epoch: u64,
) {
    match output {
        DecodedFrameOutput::Gpu {
            texture,
            subresource,
            lease,
            crop,
            width,
            height,
            decode_time_us,
        } => {
            let _ = buf_pool_tx.try_send(buffer);
            frame_queue.push(StreamFrame {
                queued_at: Instant::now(),
                width,
                height,
                latency_us: decode_time_us,
                recovery_epoch,
                payload: StreamFrameData::Gpu {
                    texture,
                    subresource,
                    lease,
                    crop,
                },
            });
        }
        DecodedFrameOutput::Cpu {
            width,
            height,
            decode_time_us,
        } => {
            frame_queue.push(StreamFrame {
                queued_at: Instant::now(),
                width,
                height,
                latency_us: decode_time_us,
                recovery_epoch,
                payload: StreamFrameData::Cpu { data: buffer },
            });
        }
    }
}

pub(super) fn validate_reply(
    reply: &core_protocol::ServerHello,
    offered: &[VideoCodec],
    fps: u32,
) -> Result<(), String> {
    if reply.protocol_version != u32::from(core_protocol::PROTOCOL_VERSION) {
        return Err("Несовместимая версия хоста".into());
    }
    if !offered.contains(&reply.selected_codec) {
        return Err("Хост выбрал недоступный декодер".into());
    }
    if reply.session_id == 0
        || reply.video_port == 0
        || !core_protocol::valid_stream_size(reply.width, reply.height)
        || reply.target_fps != fps
        || !(core_protocol::MIN_FPS..=core_protocol::MAX_FPS).contains(&reply.target_fps)
    {
        return Err("Хост вернул некорректные параметры видео".into());
    }
    Ok(())
}

#[test]
fn v3_rejects_v2_server_before_decoder() {
    let reply = core_protocol::ServerHello {
        protocol_version: 2,
        session_id: 77,
        ..Default::default()
    };
    assert!(
        validate_reply(&reply, &[reply.selected_codec], reply.target_fps)
            .unwrap_err()
            .contains("версия")
    );
}

pub(super) struct DecoderWorker {
    queue: Arc<RawFrameQueue>,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl Drop for DecoderWorker {
    fn drop(&mut self) {
        self.queue.close();
        if let Some(t) = self.handle.take() {
            join_thread(t);
        }
    }
}
pub(super) fn join_thread(t: std::thread::JoinHandle<()>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(move || {
            let _ = t.join();
        });
    } else {
        let _ = t.join();
    }
}

pub(super) struct DecoderInput {
    pub(super) frame: core_transport::ReassembledFrame,
    pub(super) recovery_epoch: u64,
    pub(super) recycle: Option<crossbeam_channel::Sender<Vec<u8>>>,
}

impl Drop for DecoderInput {
    fn drop(&mut self) {
        if let Some(tx) = &self.recycle {
            if self.frame.data.capacity() <= 1024 * 1024 {
                let _ = tx.try_send(std::mem::take(&mut self.frame.data));
            }
        }
    }
}

pub(super) struct DecoderChannels {
    pub(super) worker: DecoderWorker,
    pub(super) frame_queue: Arc<DecodedFrameQueue>,
    pub(super) raw_frame_queue: Arc<RawFrameQueue>,
    pub(super) device_reset_tx: mpsc::UnboundedSender<Arc<DecoderProbe>>,
    pub(super) monitor_resize_tx: mpsc::UnboundedSender<(u32, u32)>,
    pub(super) buf_pool_tx_session: crossbeam_channel::Sender<Vec<u8>>,
}

pub(super) fn start_decoder(
    reply: &core_protocol::ServerHello,
    d3d11_device: Option<ID3D11Device>,
    probe: Arc<DecoderProbe>,
    is_running_dec: Arc<AtomicBool>,
    control_cmd_tx_dec: mpsc::UnboundedSender<ControlMessage>,
) -> Result<(DecoderChannels, tokio::sync::oneshot::Receiver<bool>), String> {
    let session_id = reply.session_id;
    let negotiated_codec = reply.selected_codec;
    let negotiated_fps = reply.target_fps;
    let (initial_width, initial_height) = (reply.width, reply.height);
    let (device_reset_tx, mut device_reset_rx) = mpsc::unbounded_channel::<Arc<DecoderProbe>>();
    let (monitor_resize_tx, mut monitor_resize_rx) = mpsc::unbounded_channel::<(u32, u32)>();
    // Пул буферов кадров (Zero-Allocation Buffer Pool); в GPU zero-copy режиме память выделяется лениво.
    let (buf_pool_tx, buf_pool_rx) = crossbeam_channel::bounded::<Vec<u8>>(8);
    let initial_prealloc_size = (initial_width as usize)
        .saturating_mul(initial_height as usize)
        .saturating_mul(3)
        / 2;
    if d3d11_device.is_none() {
        for _ in 0..2 {
            let _ = buf_pool_tx.try_send(Vec::with_capacity(initial_prealloc_size));
        }
    }
    let buf_pool_tx_session = buf_pool_tx.clone();
    let frame_queue = Arc::new(DecodedFrameQueue::new(2, buf_pool_tx.clone()));
    let frame_queue_dec = Arc::clone(&frame_queue);
    let raw_frame_queue = Arc::new(RawFrameQueue::new(RAW_FRAME_QUEUE_CAPACITY));
    let raw_frame_queue_dec = Arc::clone(&raw_frame_queue);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    let handle=std::thread::Builder::new()
        .name("video-decoder".into())
        .spawn(move || {
            let mut active_width = initial_width;
            let mut active_height = initial_height;
            let mut prealloc_size = initial_prealloc_size;
            let mut active_d3d11_device = d3d11_device;
            let mut decoder_opt = create_mft_decoder(
                active_width,
                active_height,
                negotiated_codec,
                negotiated_fps,
                active_d3d11_device.as_ref(),
            );

            if decoder_opt.is_none(){
                probe.invalidate();
            }
            drop(probe);
            if ready_tx.send(decoder_opt.is_some()).is_err() || decoder_opt.is_none() {
                return;
            }
            let mut last_decode_warn = Instant::now() - Duration::from_secs(5);
            let mut suppressed_decode_warns = 0u32;
            const DECODER_RESET_COOLDOWN: Duration = Duration::from_millis(400);
            const DECODER_RECREATE_COOLDOWN: Duration = Duration::from_millis(500);
            let mut last_decoder_idr_request = Instant::now() - DECODER_RESET_COOLDOWN;
            let mut last_decoder_recreate = Instant::now() - DECODER_RECREATE_COOLDOWN;
            let mut request_decoder_reset = |epoch: u64| {
                if last_decoder_idr_request.elapsed() >= DECODER_RESET_COOLDOWN
                    && raw_frame_queue_dec.generation.compare_exchange(
                        epoch, epoch.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire,
                    ).is_ok()
                {
                    let _ = control_cmd_tx_dec.send(ControlMessage::RequestKeyframe {
                        session_id,
                        reason: core_protocol::KeyframeReason::DecoderReset,
                    });
                    last_decoder_idr_request = Instant::now();
                }
            };

            let mut active_epoch = 0;
            while is_running_dec.load(Ordering::Acquire) {
                match raw_frame_queue_dec.pop_blocking() {
                    Some(input) => {
                        let assembled_frame=&input.frame;
                        let recovery_epoch=input.recovery_epoch;
                        if assembled_frame.session_id != session_id {
                            continue;
                        }
                        if let Ok(mut probe) = device_reset_rx.try_recv() {
                            while let Ok(next) = device_reset_rx.try_recv() {
                                probe = next;
                            }
                            decoder_opt = None;
                            active_d3d11_device = probe.routes().into_iter()
                                .find(|r| r.codec == negotiated_codec)
                                .and_then(|route|probe.device_for(route));
                        }

                        if active_epoch != recovery_epoch {
                            active_epoch = recovery_epoch;
                            if let Some(ref mut decoder) = decoder_opt {
                                decoder.flush();
                            }
                        }
                        let mut monitor_switched = false;
                        while let Ok((new_w, new_h)) = monitor_resize_rx.try_recv() {
                            if new_w > 0 && new_h > 0 && (new_w != active_width || new_h != active_height) {
                                active_width = new_w;
                                active_height = new_h;
                                prealloc_size = (active_width as usize)
                                    .saturating_mul(active_height as usize)
                                    .saturating_mul(3)
                                    / 2;
                                monitor_switched = true;
                            }
                        }
                        if monitor_switched {
                            if let Some(ref mut decoder) = decoder_opt {
                                decoder.flush();
                            }
                            tracing::info!(
                                "Переключение монитора подтверждено: ожидаемый размер кадра декодера {}x{}",
                                active_width,
                                active_height
                            );
                        }

                        let mut buffer = buf_pool_rx
                            .try_recv()
                            .unwrap_or_else(|_| Vec::with_capacity(prealloc_size));

                        if let Some(ref mut decoder) = decoder_opt {
                            match decoder.decode_into_output(&assembled_frame.data, &mut buffer) {
                                Ok(Some(output)) => {
                                    dispatch_decoded_output(
                                        output,
                                        buffer,
                                        &frame_queue_dec,
                                        &buf_pool_tx,
                                        recovery_epoch,
                                    );
                                }
                                Ok(None) => {
                                    let _ = buf_pool_tx.try_send(buffer);
                                }
                                Err(e) => {
                                    if last_decode_warn.elapsed() >= Duration::from_secs(1) {
                                        if suppressed_decode_warns > 0 {
                                            tracing::warn!(
                                                "Ошибка декодера (пропущено ещё {} похожих): {:?}",
                                                suppressed_decode_warns,
                                                e
                                            );
                                            suppressed_decode_warns = 0;
                                        } else {
                                            tracing::warn!("Ошибка декодера: {:?}", e);
                                        }
                                        last_decode_warn = Instant::now();
                                    } else {
                                        suppressed_decode_warns =
                                            suppressed_decode_warns.saturating_add(1);
                                    }
                                    if assembled_frame.is_keyframe {
                                        if last_decoder_recreate.elapsed()
                                            >= DECODER_RECREATE_COOLDOWN
                                        {
                                            last_decoder_recreate = Instant::now();
                                            decoder_opt = None;
                                            let recreated = create_mft_decoder(
                                                active_width,
                                                active_height,
                                                negotiated_codec,
                                                negotiated_fps,
                                                active_d3d11_device.as_ref(),
                                            );
                                            if let Some(mut new_dec) = recreated {
                                                match new_dec.decode_into_output(
                                                    &assembled_frame.data,
                                                    &mut buffer,
                                                ) {
                                                    Ok(Some(output)) => {
                                                        dispatch_decoded_output(
                                                            output,
                                                            buffer,
                                                            &frame_queue_dec,
                                                            &buf_pool_tx,
                                                            recovery_epoch,
                                                        );
                                                        decoder_opt = Some(new_dec);
                                                    }
                                                    Ok(None) => {
                                                        let _ = buf_pool_tx.try_send(buffer);
                                                        decoder_opt = Some(new_dec);
                                                    }
                                                    Err(_) => {
                                                        active_d3d11_device = None;
                                                        request_decoder_reset(recovery_epoch);
                                                        let _ = buf_pool_tx.try_send(buffer);
                                                    }
                                                }
                                            } else {
                                                active_d3d11_device = None;
                                                request_decoder_reset(recovery_epoch);
                                                let _ = buf_pool_tx.try_send(buffer);
                                            }
                                        } else {
                                            request_decoder_reset(recovery_epoch);
                                            let _ = buf_pool_tx.try_send(buffer);
                                        }
                                    } else {
                                        request_decoder_reset(recovery_epoch);
                                        let _ = buf_pool_tx.try_send(buffer);
                                    }
                                }
                            }
                        } else if assembled_frame.is_keyframe
                            && last_decoder_recreate.elapsed() >= DECODER_RECREATE_COOLDOWN
                        {
                            last_decoder_recreate = Instant::now();
                            if let Some(mut new_dec) = create_mft_decoder(
                                active_width,
                                active_height,
                                negotiated_codec,
                                negotiated_fps,
                                active_d3d11_device.as_ref(),
                            ) {
                                match new_dec
                                    .decode_into_output(&assembled_frame.data, &mut buffer)
                                {
                                    Ok(Some(output)) => {
                                        dispatch_decoded_output(
                                            output,
                                            buffer,
                                            &frame_queue_dec,
                                            &buf_pool_tx,
                                            recovery_epoch,
                                        );
                                        decoder_opt = Some(new_dec);
                                    }
                                    Ok(None) => {
                                        let _ = buf_pool_tx.try_send(buffer);
                                        decoder_opt = Some(new_dec);
                                    }
                                    Err(_) => {
                                        active_d3d11_device = None;
                                        request_decoder_reset(recovery_epoch);
                                        let _ = buf_pool_tx.try_send(buffer);
                                    }
                                }
                            } else {
                                active_d3d11_device = None;
                                request_decoder_reset(recovery_epoch);
                                let _ = buf_pool_tx.try_send(buffer);
                            }
                        } else {
                            request_decoder_reset(recovery_epoch);
                            let _ = buf_pool_tx.try_send(buffer);
                        }
                    }
                    None => break,
                }
            }
        })
        .map_err(|e| format!("Не удалось запустить поток декодера: {e}"))?;
    Ok((
        DecoderChannels {
            worker: DecoderWorker {
                queue: raw_frame_queue.clone(),
                handle: Some(handle),
            },
            frame_queue,
            raw_frame_queue,
            device_reset_tx,
            monitor_resize_tx,
            buf_pool_tx_session,
        },
        ready_rx,
    ))
}

pub(super) fn decompress_cursor_rgba(
    width: u16,
    height: u16,
    rgba_zstd: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if !(1..=core_protocol::MAX_CURSOR_DIM).contains(&width)
        || !(1..=core_protocol::MAX_CURSOR_DIM).contains(&height)
    {
        return Err("cursor dimensions out of range");
    }
    if rgba_zstd.is_empty() || rgba_zstd.len() > core_protocol::MAX_CURSOR_COMPRESSED_BYTES {
        return Err("cursor compressed payload size out of range");
    }
    let expected = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|n| n.checked_mul(4))
        .ok_or("cursor dimensions overflow")?;
    host_server::decompress_bounded_zstd(rgba_zstd, expected)
        .map_err(|_| "cursor zstd decompression failed or size mismatch")
}

pub(super) fn apply_cursor_shape_msg(
    state: &parking_lot::Mutex<RemoteCursorState>,
    shape_id: u64,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba_zstd: &[u8],
) -> Result<bool, &'static str> {
    if shape_id == 0 {
        return Err("cursor shape_id must be non-zero");
    }
    if !(1..=core_protocol::MAX_CURSOR_DIM).contains(&width)
        || !(1..=core_protocol::MAX_CURSOR_DIM).contains(&height)
    {
        return Err("cursor dimensions out of range");
    }
    if hotspot_x >= width || hotspot_y >= height {
        return Err("cursor hotspot out of bounds");
    }
    if !state.lock().active {
        return Ok(false);
    }
    let rgba = decompress_cursor_rgba(width, height, rgba_zstd)?;
    Ok(state.lock().set_shape(DecodedCursorShape {
        shape_id,
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba,
    }))
}

fn startup_display_probe(
    session_id: u64,
    state: &mut (PrivacyDisplayState, Option<Instant>),
    attempts: &mut u8,
) -> Option<ControlMessage> {
    if !matches!(state, (PrivacyDisplayState::Switching, None)) {
        return None;
    }
    if *attempts >= 5 {
        state.0 = PrivacyDisplayState::Error(
            "Хост не подтвердил состояние экранов. Можно восстановить мониторы.".into(),
            None,
        );
        return None;
    }
    *attempts += 1;
    Some(ControlMessage::HudProbe {
        session_id,
        screens: false,
    })
}

fn apply_display_report(
    state: &mut (PrivacyDisplayState, Option<Instant>),
    privacy: bool,
    restore_failed: bool,
) {
    if state.1.is_some() {
        return;
    }
    if restore_failed && privacy {
        state.0 = PrivacyDisplayState::from_ack(
            true,
            Some("Не удалось восстановить физические экраны".into()),
        );
    } else if let PrivacyDisplayState::Error(_, Some(known)) = &mut state.0 {
        *known = privacy;
    } else {
        state.0 = PrivacyDisplayState::from_ack(privacy, None);
    }
}

#[test]
fn reconnect_syncs_display_without_toggling_or_overwriting_pending_switches() {
    let mut state = (PrivacyDisplayState::Switching, None);
    let mut attempts = 0;
    assert!(matches!(
        startup_display_probe(12, &mut state, &mut attempts),
        Some(ControlMessage::HudProbe {
            session_id: 12,
            screens: false
        })
    ));
    apply_display_report(&mut state, true, false);
    assert_eq!(state.0, PrivacyDisplayState::On);
    assert!(!state.0.physical());
    assert!(startup_display_probe(12, &mut state, &mut attempts).is_none());
    state = (PrivacyDisplayState::Switching, Some(Instant::now()));
    apply_display_report(&mut state, true, false);
    assert_eq!(state.0, PrivacyDisplayState::Switching);
    assert!(startup_display_probe(12, &mut state, &mut attempts).is_none());
}

#[test]
fn lost_display_reports_leave_restore_available_and_accept_late_status() {
    let mut state = (PrivacyDisplayState::Switching, None);
    let mut attempts = 0;
    for _ in 0..5 {
        assert!(startup_display_probe(13, &mut state, &mut attempts).is_some());
    }
    assert!(startup_display_probe(13, &mut state, &mut attempts).is_none());
    assert!(matches!(state.0, PrivacyDisplayState::Error(_, None)));
    assert!(!state.0.physical());
    apply_display_report(&mut state, false, false);
    assert_eq!(state.0, PrivacyDisplayState::Off);
}

pub(super) async fn spawn_streaming_pipeline(
    host_endpoint: String,
    config: &AppConfig,
    display: (u32, u32, u32, f32),
    probe: Arc<DecoderProbe>,
    is_running: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    proxy: Option<EventLoopProxy<tray::Event>>,
) -> Result<StreamingSession, String> {
    let started = Instant::now();
    let mut tasks = Vec::new();

    let metrics = Arc::new(VideoMetrics::default());
    let rx_metrics = Arc::clone(&metrics);
    let current_rtt_us = Arc::new(AtomicU32::new(0));

    // 0. Асинхронное разрешение имени хоста или IP-адреса без блокировки UI-потока
    let resolved_addrs: Vec<SocketAddr> = tokio::select! {
        _ = cancel_notify.notified() => {
            is_running.store(false, Ordering::SeqCst);
            return Err("Подключение отменено".to_string());
        }
        res = tokio::net::lookup_host(&host_endpoint) => {
            res.map_err(|e| format!("Не удалось разрешить адрес '{}': {}", host_endpoint, e))?
                .collect()
        }
    };
    let host_ctrl_addr = resolved_addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| resolved_addrs.into_iter().next())
        .ok_or_else(|| format!("Адрес '{}' не разрешился ни в один IP", host_endpoint))?;

    let bind_addr = if host_ctrl_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };

    // 1. Создаем сокет управления на динамическом свободном порту (с учётом IPv4/IPv6 семейства)
    let control_socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| format!("Не удалось создать сокет управления: {:?}", e))?;
    let control_socket = Arc::new(control_socket);
    core_transport::optimize_udp_socket(&control_socket);

    // 2. Создаем видеосокет на динамическом свободном порту с буфером 8 МБ
    let video_socket_std = std::net::UdpSocket::bind(bind_addr)
        .map_err(|e| format!("Не удалось открыть локальный видеосокет: {:?}", e))?;
    let local_video_port = video_socket_std
        .local_addr()
        .map_err(|e| format!("Ошибка определения локального видеопорта: {:?}", e))?
        .port();

    core_transport::optimize_std_udp_socket(&video_socket_std);
    {
        let sock_ref = socket2::SockRef::from(&video_socket_std);
        let _ = sock_ref.set_recv_buffer_size(8 * 1024 * 1024);
    }
    // 5 мс read_timeout позволяет вовремя опрашивать collect_pending_nacks даже при потере хвоста кадра
    let _ = video_socket_std.set_read_timeout(Some(Duration::from_millis(5)));
    let token = config
        .client_tokens
        .get(&host_endpoint)
        .copied()
        .ok_or("Укажите токен этого хоста")?;
    let probe_task = probe.clone();
    let decoder_routes = tokio::task::spawn_blocking(move || probe_task.routes());
    let control_socket = Arc::new(tokio::select! {
        _=cancel_notify.notified()=>return Err("Отменено".into()),
        r=core_transport::secure::Control::connect(control_socket,host_ctrl_addr,token)=>r.map_err(|e|format!("Не удалось установить защищённое соединение. Проверьте адрес, токен и версию хоста ({e})"))?,
    });
    let video_socket = control_socket.media(video_socket_std);

    // 3. Отправляем ClientHello с динамическим портом local_video_port и ожидаем ServerHello
    let profile = config.profile(&host_endpoint);
    let target_bitrate = core_protocol::video_kbps(profile.bitrate_mbps);
    let target_fps = profile.target_fps;

    let mut routes = tokio::select! {
        _ = cancel_notify.notified() => return Err("Подключение отменено".into()),
        result = decoder_routes => result.map_err(|e|e.to_string())?,
    };
    let preference = (!profile.auto_codec).then_some(profile.preferred_codec);
    rank_routes(&mut routes, preference, target_fps);
    tracing::debug!(?routes, ?preference, target_fps, "ranked decoder paths");
    let offered: Vec<_> = routes.iter().map(|route| route.codec).collect();
    let offer = ClientHello {
        client_name: "remote-ward-client".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: core_protocol::PROTOCOL_VERSION as u32,
        client_token: token,
        supported_codecs: offered,
        preferred_codec: None,
        screen_width: display.0,
        screen_height: display.1,
        target_fps,
        display_refresh_rate: display.2,
        supports_tearing: config.fastsync_tearing,
        dpi_scale: display.3,
        video_port: local_video_port,
        supports_nack: true,
    };
    let (control_cmd_tx, mut control_cmd_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let handshake = handshake::Handshake {
        socket: control_socket.as_ref(),
        host: host_ctrl_addr,
        running: &is_running,
        cancel: &cancel_notify,
        rate: target_bitrate,
        size: profile.stream_size,
    };
    let prepared = Instant::now();
    let mut reply_at = prepared;
    let (server_hello, channels) = handshake
        .negotiate(offer, |reply| {
            reply_at = Instant::now();
            let route = routes
                .iter()
                .copied()
                .find(|r| r.codec == reply.selected_codec)
                .ok_or("Нет проверенного декодера")?;
            tracing::info!(?route, "preparing client decoder");
            start_decoder(
                reply,
                probe.device_for(route),
                probe.clone(),
                is_running.clone(),
                control_cmd_tx.clone(),
            )
        })
        .await?;
    let decoder_ready = Instant::now();
    let DecoderChannels {
        worker,
        frame_queue,
        raw_frame_queue,
        device_reset_tx,
        monitor_resize_tx,
        buf_pool_tx_session,
    } = channels;
    let cursor_proxy = proxy.clone();
    let _ = frame_queue.proxy.set(proxy);
    let session_id = server_hello.session_id;
    control_socket.activate(host_ctrl_addr, session_id);
    control_socket.set_outbound_rate(target_bitrate.min(3_000));
    tracing::info!(session_id,codec=?server_hello.selected_codec,width=server_hello.width,height=server_hello.height,fps=server_hello.target_fps,"decoder ready");
    let host_video_addr = SocketAddr::new(host_ctrl_addr.ip(), server_hello.video_port);
    let (input_tx, mut input_rx) = InputSender::channel();
    let current_monitor_shared = Arc::new(AtomicU32::new(0));
    let current_monitor_shared_ctrl = Arc::clone(&current_monitor_shared);
    let privacy_display_state = Arc::new(parking_lot::Mutex::new((
        PrivacyDisplayState::Switching,
        None::<Instant>,
    )));
    let privacy_display_ctrl = Arc::clone(&privacy_display_state);
    let privacy_display_ping = Arc::clone(&privacy_display_state);
    let microphone = Arc::new(parking_lot::Mutex::new(Microphone::default()));
    let mut sound = crate::audio_player::Sound::default();
    if std::env::var_os("REMOTE_WARD_BENCH_DIR").is_some() {
        sound.playback_window = Some(Default::default());
    }
    let sound = Arc::new(sound);
    sound
        .enabled
        .store(profile.audio_enabled, Ordering::Release);
    sound.volume.store(100, Ordering::Relaxed);
    let sound_ctrl = sound.clone();
    let mic_ctrl = microphone.clone();
    let control_feedback = control_cmd_tx.clone();
    let mic_sender = Arc::new(parking_lot::Mutex::new(
        host_server::audio::AudioTx::default(),
    ));
    let mic_video_socket = Arc::clone(&video_socket);
    let now = Instant::now();
    let heartbeat = Arc::new(parking_lot::Mutex::new(Heartbeat::new(now)));
    let heartbeat_rx = Arc::clone(&heartbeat);
    let recovery_epoch = raw_frame_queue.generation.clone();
    let format_generation = recovery_epoch.clone();
    let input_suspended = Arc::new(AtomicBool::new(true));
    let recovery = Recovery::new(now);
    let input_suspended_ctrl = Arc::clone(&input_suspended);
    let disconnect_reason = Arc::new(parking_lot::Mutex::new(None::<String>));
    let disconnect_reason_ctrl = Arc::clone(&disconnect_reason);

    // 6. Фоновый прием Pong, SwitchMonitorAck (с проверкой src и session_id)
    let is_running_ctrl_rx = Arc::clone(&is_running);
    let cancel_ctrl_rx = Arc::clone(&cancel_notify);
    let ctrl_socket_rx = Arc::clone(&control_socket);
    let size_limit = profile.stream_size;
    let mut adaptive = profile
        .adaptive_resolution
        .then(|| resolution::AdaptiveResolution::new(size_limit));
    let report_metrics = metrics.clone();
    let mut dimensions = (server_hello.width, server_hello.height);
    report_metrics.network.lock().dimensions = dimensions;
    report_metrics.network.lock().codec = Some(server_hello.selected_codec);
    let mut last_report = 0;
    let mut probe_sequence = 0u64;
    let clip = config.clipboard.then(|| {
        let running = is_running.clone();
        let rtt = current_rtt_us.clone();
        let stats = metrics.clone();
        let outbound = control_socket.clone();
        let live = recovery.live_signal();
        host_server::clipboard::SharedExchange::start_with_access(
            control_socket.clone(),
            host_ctrl_addr,
            session_id,
            config.clipboard_files,
            move || running.load(Ordering::Acquire) && live.load(Ordering::Acquire),
            move || !input_suspended_ctrl.load(Ordering::Acquire),
            move |_| {
                let slow = rtt.load(Ordering::Relaxed) > 80_000
                    || stats.network.lock().missing > 0
                    || outbound.outbound_delay() >= Duration::from_millis(30);
                let available = target_bitrate
                    .min(3_000)
                    .saturating_sub(host_server::audio::MIC_WIRE_KBPS);
                (host_server::clipboard::transfer_kbps(available, slow), slow)
            },
        )
    });
    let clipboard = clip.as_ref().map(|exchange| exchange.progress.clone());
    let files = if config.file_transfer {
        let running = is_running.clone();
        let stats = metrics.clone();
        host_server::transfer::Endpoint::start(
            control_socket.clone(),
            host_ctrl_addr,
            session_id,
            false,
            move || running.load(Ordering::Acquire),
            move || {
                (
                    target_bitrate
                        .min(3000)
                        .saturating_sub(host_server::audio::MIC_WIRE_KBPS),
                    stats.network.lock().missing > 0,
                )
            },
        )
        .map_err(|_| tracing::warn!("Не удалось запустить передачу файлов"))
        .ok()
    } else {
        None
    };
    let transfer = files.as_ref().map(|peer| peer.handle.clone());
    let has_files = files.is_some();
    let desired_caps = core_protocol::CAP_CURSOR
        | if has_files {
            core_protocol::CAP_FILES
        } else {
            0
        };
    let cursor_state = Arc::new(parking_lot::Mutex::new(RemoteCursorState::default()));
    let cursor_state_ctrl = Arc::clone(&cursor_state);
    let cursor_state_ping = Arc::clone(&cursor_state);
    let caps_replied = Arc::new(AtomicBool::new(false));
    let caps_replied_ctrl = Arc::clone(&caps_replied);
    let caps_replied_ping = Arc::clone(&caps_replied);
    let _ = control_cmd_tx.send(ControlMessage::Capabilities {
        session_id,
        bits: desired_caps,
        reply: false,
    });
    let current_rtt_rx = Arc::clone(&current_rtt_us);
    let feedback_heartbeat = heartbeat.clone();
    tasks.push(tokio::spawn(async move {
        let mut buf = [0u8; core_protocol::MAX_CONTROL_PACKET_SIZE as usize + 1];
        loop {
            let stopped = cancel_ctrl_rx.notified();
            if !is_running_ctrl_rx.load(Ordering::Acquire) {
                break;
            }
            let recv_res = tokio::select! {
                _ = stopped => break,
                res = ctrl_socket_rx.recv_from(&mut buf) => res,
            };
            match recv_res {
                Ok((len, src)) => {
                    if src != host_ctrl_addr {
                        continue;
                    }
                    if let Ok(msg) = ControlMessage::from_packet(&buf[..len]) {
                        if let Err(reason) = msg.validate() {
                            tracing::debug!(reason, "rejected invalid control message");
                            continue;
                        }
                        if msg.session_id() != Some(session_id) {
                            continue;
                        }
                        match msg {
                            ControlMessage::Capabilities {
                                bits, reply: true, ..
                            } => {
                                caps_replied_ctrl.store(true, Ordering::Release);
                                if (bits & core_protocol::CAP_CURSOR) != 0 {
                                    cursor_state_ctrl.lock().activate();
                                }
                                if let Some(peer) = &files {
                                    peer.negotiate(bits);
                                }
                            }
                            ControlMessage::CursorShape {
                                shape_id,
                                width,
                                height,
                                hotspot_x,
                                hotspot_y,
                                rgba_zstd,
                                ..
                            } => match apply_cursor_shape_msg(
                                &cursor_state_ctrl,
                                shape_id,
                                width,
                                height,
                                hotspot_x,
                                hotspot_y,
                                &rgba_zstd,
                            ) {
                                Ok(true) => {
                                    if let Some(ref p) = cursor_proxy {
                                        let _ = p.send_event(tray::Event::Wake);
                                    }
                                }
                                Ok(false) => {}
                                Err(reason) => {
                                    tracing::debug!(
                                        shape_id,
                                        width,
                                        height,
                                        reason,
                                        "rejected cursor shape"
                                    );
                                }
                            },
                            ControlMessage::CursorState {
                                shape_id,
                                x,
                                y,
                                visible,
                                ..
                            } => {
                                let changed = cursor_state_ctrl.lock().set_pos(CursorPos {
                                    shape_id,
                                    x,
                                    y,
                                    visible,
                                });
                                if changed {
                                    if let Some(ref p) = cursor_proxy {
                                        let _ = p.send_event(tray::Event::Wake);
                                    }
                                }
                            }
                            ControlMessage::Transfer { id, packet, .. } => {
                                if let Some(peer) = &files {
                                    peer.receive(session_id, id, packet);
                                }
                            }
                            ControlMessage::ClipboardSync { packet, .. } => {
                                if let Some(exchange) = &clip {
                                    exchange.receive(packet);
                                }
                            }
                            ControlMessage::SwitchMonitorAck {
                                monitor_index,
                                width,
                                height,
                                ..
                            } => {
                                current_monitor_shared_ctrl.store(monitor_index, Ordering::Relaxed);
                                if core_protocol::valid_stream_size(width, height)
                                    && size_limit.fit((width, height)) == (width, height)
                                {
                                    dimensions = (width, height);
                                    report_metrics.network.lock().dimensions = dimensions;
                                    let _ = monitor_resize_tx.send(dimensions);
                                    format_generation.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                            ControlMessage::PrivacyDisplayAck {
                                enabled,
                                width,
                                height,
                                error,
                                ..
                            } => {
                                {
                                    let mut guard = privacy_display_ctrl.lock();
                                    guard.1 = None;
                                    guard.0 = PrivacyDisplayState::from_ack(enabled, error.clone());
                                }
                                if error.is_none() {
                                    if enabled {
                                        current_monitor_shared_ctrl.store(0, Ordering::Relaxed);
                                    }
                                    if core_protocol::valid_stream_size(width, height)
                                        && size_limit.fit((width, height)) == (width, height)
                                    {
                                        dimensions = (width, height);
                                        report_metrics.network.lock().dimensions = dimensions;
                                        let _ = monitor_resize_tx.send(dimensions);
                                        format_generation.fetch_add(1, Ordering::AcqRel);
                                    }
                                }
                            }
                            ControlMessage::HudReport {
                                monitors,
                                selected,
                                privacy,
                                restore_failed,
                                video_kbps,
                                fps,
                                cable,
                                ..
                            } => {
                                let mut details = report_metrics.details.lock();
                                if let Some(monitors) = monitors {
                                    details.monitors = monitors.into_iter().take(32).collect();
                                }
                                details.cable = cable;
                                details.fps = fps;
                                details.video_kbps = video_kbps;
                                details.updated = Some(Instant::now());
                                current_monitor_shared_ctrl.store(selected, Ordering::Relaxed);
                                apply_display_report(
                                    &mut privacy_display_ctrl.lock(),
                                    privacy,
                                    restore_failed,
                                );
                            }
                            ControlMessage::StreamReport {
                                sequence,
                                width,
                                height,
                                capture_us,
                                encode_us,
                                mic_ready,
                                mic_generation,
                                ..
                            } if sequence > last_report
                                && core_protocol::valid_stream_size(width, height)
                                && size_limit.fit((width, height)) == (width, height) =>
                            {
                                last_report = sequence;
                                if dimensions != (width, height) {
                                    dimensions = (width, height);
                                    let _ = monitor_resize_tx.send(dimensions);
                                    format_generation.fetch_add(1, Ordering::AcqRel);
                                    // The first IDR can arrive before its control acknowledgement.
                                    let _ =
                                        control_feedback.send(ControlMessage::RequestKeyframe {
                                            session_id,
                                            reason: core_protocol::KeyframeReason::DecoderReset,
                                        });
                                }
                                let mut sample = report_metrics.network.lock();
                                sample.dimensions = dimensions;
                                sample.reported_at = Some(Instant::now());
                                sample.capture_us = capture_us;
                                sample.encode_us = encode_us;
                                drop(sample);
                                let mut mic = mic_ctrl.lock();
                                if let Some(enabled) = mic.reconcile(mic_generation, mic_ready) {
                                    let _ = control_feedback.send(ControlMessage::SetMicEnabled {
                                        session_id,
                                        generation: mic.generation,
                                        enabled,
                                    });
                                }
                            }
                            ControlMessage::HostAudioAck { enabled, .. } => {
                                sound_ctrl.confirmed.store(
                                    sound_ctrl.enabled.load(Ordering::Acquire) == enabled,
                                    Ordering::Release,
                                );
                            }
                            ControlMessage::MicStatusAck {
                                generation,
                                enabled,
                                error,
                                ..
                            } => {
                                let mut mic = mic_ctrl.lock();
                                if !mic.accepts(generation, enabled, error.is_some()) {
                                    continue;
                                }
                                mic.pending = None;
                                mic.error = error;
                                if mic.error.is_some() {
                                    mic.capture = None;
                                    mic.advance();
                                    let _ = control_feedback.send(ControlMessage::SetMicEnabled {
                                        session_id,
                                        generation: mic.generation,
                                        enabled: false,
                                    });
                                } else if enabled {
                                    let mic_gen = mic.generation;
                                    if mic.capture.is_some() {
                                        mic.host_ready = true;
                                        continue;
                                    }
                                    drop(mic);
                                    let sock = Arc::clone(&mic_video_socket);
                                    let is_run = Arc::clone(&is_running_ctrl_rx);
                                    let audio_tx = mic_sender.clone();
                                    audio_tx.lock().restart();
                                    let level = sound_ctrl.clone();
                                    let input = level.input.lock().clone();
                                    let capture =
                                        host_server::WasapiAudioCapture::start_selected_microphone(
                                            input,
                                            move || is_run.load(Ordering::Acquire),
                                            move |pcm, ts_us| {
                                                if level.meter.load(Ordering::Relaxed) {
                                                    let peak = pcm
                                                        .chunks_exact(2)
                                                        .map(|p| {
                                                            i16::from_le_bytes([p[0], p[1]])
                                                                .unsigned_abs()
                                                                as u32
                                                        })
                                                        .max()
                                                        .unwrap_or(0);
                                                    level.peak.fetch_max(peak, Ordering::Relaxed);
                                                }
                                                audio_tx.lock().send(
                                                    session_id,
                                                    core_protocol::ChannelId::AudioClientToHost,
                                                    ts_us,
                                                    pcm,
                                                    |packet| {
                                                        let _ =
                                                            sock.send_to(packet, host_video_addr);
                                                    },
                                                );
                                            },
                                        );
                                    let mut mic = mic_ctrl.lock();
                                    let still_active = is_running_ctrl_rx.load(Ordering::Acquire)
                                        && mic.generation == mic_gen
                                        && mic.capture.is_none()
                                        && mic.error.is_none();
                                    if !still_active {
                                        drop(mic);
                                        drop(capture);
                                        continue;
                                    }
                                    match capture {
                                        Ok(cap) => {
                                            mic.capture = Some(cap);
                                            mic.host_ready = true;
                                        }
                                        Err(e) => {
                                            mic.error = Some(format!(
                                                "Не удалось открыть микрофон на клиенте: {e}"
                                            ));
                                            mic.advance();
                                            let _ = control_feedback.send(
                                                ControlMessage::SetMicEnabled {
                                                    generation: mic.generation,
                                                    session_id,
                                                    enabled: false,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                            ControlMessage::Pong {
                                sequence,
                                send_timestamp_us,
                                ..
                            } => {
                                if let Some(rtt) = heartbeat_rx.lock().pong(
                                    sequence,
                                    send_timestamp_us,
                                    Instant::now(),
                                ) {
                                    let prev = current_rtt_rx.load(Ordering::Relaxed);
                                    let smoothed = smooth_rtt_us(prev, rtt);
                                    current_rtt_rx.store(smoothed, Ordering::Relaxed);
                                }
                            }
                            ControlMessage::Disconnect { reason, .. } => {
                                tracing::warn!("Сервер завершил сеанс: {}", reason);
                                *disconnect_reason_ctrl.lock() = Some(reason);
                                is_running_ctrl_rx.store(false, Ordering::SeqCst);
                                cancel_ctrl_rx.notify_waiters();
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => {
                    tokio::select! {
                        _ = cancel_ctrl_rx.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            }
        }
    }));

    // 7. Фоновый Ping каждую 1 секунду с мгновенной отменой через Notify
    let is_running_ping = Arc::clone(&is_running);
    let cancel_ping = Arc::clone(&cancel_notify);
    let ctrl_socket_ping = Arc::clone(&control_socket);
    let heartbeat_tx = Arc::clone(&heartbeat);
    let mic_ping = microphone.clone();
    let audio_ping = sound.clone();
    let commands = control_cmd_tx.clone();
    tasks.push(tokio::spawn(async move {
        let mut caps_attempts = 1u32;
        let mut display_attempts = 0;
        let mut audio_ticks = 0u32;
        let mut ticks = tokio::time::interval(health::PING_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while is_running_ping.load(Ordering::Acquire) {
            tokio::select! {
                _ = cancel_ping.notified() => break,
                _ = ticks.tick() => {}
            }
            if !is_running_ping.load(Ordering::Acquire) {
                break;
            }
            if let Some(probe) = startup_display_probe(
                session_id,
                &mut privacy_display_ping.lock(),
                &mut display_attempts,
            ) {
                let _ = commands.send(probe);
            }
            let cursor_active = cursor_state_ping.lock().active;
            let need_caps_retry =
                !caps_replied_ping.load(Ordering::Acquire) || (has_files && !cursor_active);
            if need_caps_retry && caps_attempts < 5 {
                caps_attempts += 1;
                let _ = commands.send(ControlMessage::Capabilities {
                    session_id,
                    bits: desired_caps,
                    reply: false,
                });
            }
            let (sequence, send_timestamp_us) = heartbeat_tx.lock().ping(Instant::now());
            audio_ticks += 1;
            if !audio_ping.confirmed.load(Ordering::Acquire) || audio_ticks == 20 {
                audio_ticks = 0;
                let _ = commands.send(ControlMessage::SetHostAudioEnabled {
                    session_id,
                    enabled: audio_ping.enabled.load(Ordering::Acquire),
                });
            }
            {
                let mut mic = mic_ping.lock();
                if let Some(enabled) = mic.retry(Instant::now()) {
                    let _ = commands.send(ControlMessage::SetMicEnabled {
                        generation: mic.generation,
                        session_id,
                        enabled,
                    });
                }
            }
            let first = (sequence, send_timestamp_us);
            for attempt in 0..2 {
                let (sequence, send_timestamp_us) = if attempt == 0 {
                    first
                } else {
                    tokio::select! {
                        _ = cancel_ping.notified() => return,
                        _ = tokio::time::sleep(health::PING_INTERVAL / 2) => {}
                    }
                    if !is_running_ping.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(retry) = heartbeat_tx.lock().retry(first, Instant::now()) else {
                        break;
                    };
                    retry
                };
                let ping = ControlMessage::Ping {
                    session_id,
                    sequence,
                    send_timestamp_us,
                };
                if let Ok(b) = ping.to_packet() {
                    let _ = ctrl_socket_ping.send_to(&b, host_ctrl_addr).await;
                }
            }
        }
    }));

    // 8. Передача пользовательского ввода с session_id и sequence (Zero-Allocation 1000 Hz)
    let is_running_input = Arc::clone(&is_running);
    let cancel_input = Arc::clone(&cancel_notify);
    let ctrl_socket_input = Arc::clone(&control_socket);
    let input_suspended_task = Arc::clone(&input_suspended);
    let input_clip = clipboard.clone();
    let input_metrics = metrics.clone();
    tasks.push(tokio::spawn(async move {
        let mut input_buf = [0u8; 96];
        let mut input_seq = 0u32;
        let mut held = core_protocol::HeldInput::default();
        let mut coalescer = MoveCoalescer::new(MOUSE_MOVE_INTERVAL);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut controls = [false; 2];
        let mut skip_paste = false;
        let mut send_one = async |queued: Option<Instant>,
                                  event: InputEvent,
                                  controls: &mut [bool; 2],
                                  skip_paste: &mut bool,
                                  held: &mut core_protocol::HeldInput| {
            if (input_suspended_task.load(Ordering::Acquire)
                || !is_running_input.load(Ordering::Acquire))
                && !release_event(&event)
            {
                return;
            }
            if let InputEvent::Keyboard {
                scan_code,
                is_extended,
                is_down,
            } = &event
            {
                if *scan_code == 0x1d {
                    controls[*is_extended as usize] = *is_down;
                }
                if *scan_code == 0x2f && !is_extended {
                    if *is_down
                        && controls.contains(&true)
                        && input_clip.as_ref().is_some_and(|p| p.pending_copy())
                    {
                        *skip_paste = true;
                    }
                    if *skip_paste {
                        *skip_paste = *is_down;
                        return;
                    }
                }
            }
            if matches!(&event, InputEvent::Snapshot(state) if *state == Default::default()) {
                *controls = [false; 2];
                *skip_paste = false;
            }
            held.apply(&event);
            input_seq = input_seq.wrapping_add(1);
            let pkt = InputPacket::new(session_id, input_seq, event);
            if let Ok(len) = pkt.write_to_slice(&mut input_buf) {
                let sent = ctrl_socket_input
                    .send_to(&input_buf[..len], host_ctrl_addr)
                    .await;
                if let Some(at) = queued.filter(|_| sent.is_ok()) {
                    input_metrics.input_wait.lock().record(at.elapsed());
                }
            }
        };
        let mut pending_discrete: Option<TimedInput> = None;
        loop {
            if !is_running_input.load(Ordering::Acquire) {
                coalescer.clear();
                // Releases were queued before cancellation. Drain them without
                // replaying pending key presses after the session ends.
                let Some((queued, ev)) =
                    pending_discrete.take().or_else(|| input_rx.try_recv().ok())
                else {
                    break;
                };
                if release_event(&ev) {
                    send_one(queued, ev, &mut controls, &mut skip_paste, &mut held).await;
                }
                continue;
            }
            if input_suspended_task.load(Ordering::Acquire) {
                coalescer.clear();
            }
            if let Some((queued, ev)) = pending_discrete.take() {
                if let Some((m_q, m_ev)) = coalescer.flush(Instant::now()) {
                    send_one(m_q, m_ev, &mut controls, &mut skip_paste, &mut held).await;
                }
                send_one(queued, ev, &mut controls, &mut skip_paste, &mut held).await;
                continue;
            }
            let next_flush = coalescer.deadline();
            let first = tokio::select! {
                _ = cancel_input.notified() => continue,
                _ = async {
                    if let Some(deadline) = next_flush {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if let Some((m_q, m_ev)) = coalescer.take_if_due(Instant::now()) {
                        send_one(m_q, m_ev, &mut controls, &mut skip_paste, &mut held).await;
                    }
                    continue;
                }
                _ = tick.tick() => {
                    let snapshot = if input_suspended_task.load(Ordering::Acquire) {
                        Default::default()
                    } else {
                        held.clone()
                    };
                    (None, InputEvent::Snapshot(snapshot))
                }
                opt = input_rx.recv() => match opt {
                    Some(ev) => ev,
                    None => break,
                },
            };
            if is_move_event(&first.1) {
                if input_suspended_task.load(Ordering::Acquire) {
                    coalescer.clear();
                    continue;
                }
                let now = Instant::now();
                if let Some((m_q, m_ev)) = coalescer.push_move(first.0, first.1, now) {
                    send_one(m_q, m_ev, &mut controls, &mut skip_paste, &mut held).await;
                }
                for _ in 0..256 {
                    let Ok(extra) = input_rx.try_recv() else {
                        break;
                    };
                    if is_move_event(&extra.1) {
                        if let Some((m_q, m_ev)) =
                            coalescer.push_move(extra.0, extra.1, Instant::now())
                        {
                            send_one(m_q, m_ev, &mut controls, &mut skip_paste, &mut held).await;
                        }
                    } else {
                        pending_discrete = Some(extra);
                        break;
                    }
                }
            } else {
                if let Some((m_q, m_ev)) = coalescer.flush(Instant::now()) {
                    send_one(m_q, m_ev, &mut controls, &mut skip_paste, &mut held).await;
                }
                send_one(first.0, first.1, &mut controls, &mut skip_paste, &mut held).await;
            }
        }
    }));

    // 10. Задача отправки команд управления (NACK/IDR/ClientStats)
    let ctrl_socket_cmds = Arc::clone(&control_socket);
    let sent_nacks = Arc::new(parking_lot::Mutex::new(SentNacks::default()));
    let sent_commands = sent_nacks.clone();
    let is_running_commands = Arc::clone(&is_running);
    tasks.push(tokio::spawn(async move {
        while let Some(msg) = control_cmd_rx.recv().await {
            if !is_running_commands.load(Ordering::Acquire)
                && !matches!(&msg, ControlMessage::Disconnect { .. })
            {
                continue;
            }
            if let Ok(bytes) = msg.to_packet() {
                if ctrl_socket_cmds
                    .send_to(&bytes, host_ctrl_addr)
                    .await
                    .is_ok()
                {
                    if let ControlMessage::Nack {
                        missing_packet_indices,
                        ..
                    } = msg
                    {
                        let mut sent = sent_commands.lock();
                        sent.requests = sent.requests.saturating_add(1);
                        sent.indices = sent
                            .indices
                            .saturating_add(missing_packet_indices.len() as u32);
                    }
                }
            }
        }
    }));

    // 11. Поток сборки видеопакетов (FrameReassembler + NACK) без вложенного Tokio runtime
    let is_running_rx = Arc::clone(&is_running);
    let video_socket_task = Arc::clone(&video_socket);
    let control_cmd_tx_rx = control_cmd_tx.clone();
    let current_rtt_stats = Arc::clone(&current_rtt_us);
    let audio_player_task = crate::audio_player::WasapiAudioPlayer::new(sound.clone())
        .map_err(|e| tracing::warn!(%e, "Audio playback thread unavailable"))
        .ok();
    let recovery_epoch_rx = Arc::clone(&recovery_epoch);

    let raw_frame_queue_rx = raw_frame_queue.clone();
    let decoded_queue = frame_queue.clone();
    let sound_stats = sound.clone();
    let mut benchmark = bench::start();
    let mut repair = repair::RepairPolicy::new(
        server_hello.target_fps,
        std::env::var("REMOTE_WARD_REPAIR").as_deref() == Ok("extended"),
    );
    let nack_enabled = server_hello.nack_enabled;
    let receiver = std::thread::Builder::new()
        .name("video-receiver".into())
        .spawn(move || {
            let (recycle, returned) = crossbeam_channel::bounded(4);
            let mut reassembler = FrameReassembler::new(repair.max_age(0));
            reassembler.set_expected_session_id(Some(session_id));

            let mut buf = [0u8; 2048];

            let punch_header = core_protocol::DatagramHeader::new_hole_punch(session_id);
            let punch_bytes = punch_header.as_bytes();
            let _ = video_socket_task.send_to(punch_bytes, host_video_addr);
            let mut last_punch_sent = Instant::now();
            let mut startup_refresh = StartupRefresh::new(last_punch_sent);

            let mut latest_rx_frame_id: Option<u32> = None;
            let mut order = DecodeOrder::default();
            let mut need_idr = false;
            let mut active_epoch = 0;
            let mut window = ReceiveWindow::default();
            let mut window_epoch = active_epoch;
            let mut previous_complete = None;
            let mut sequence_gaps = 0u64;
            let mut reads = MediaReads::default();
            let mut previous_audio: Option<Instant> = None;
            let mut audio_intervals = bench::Timings::default();
            let mut nack_sent_window = 0u32;
            let mut last_stats_sent = Instant::now();

            while is_running_rx.load(Ordering::Acquire) {
                let epoch = recovery_epoch_rx.load(Ordering::Acquire);
                if epoch != active_epoch {
                    active_epoch = epoch;
                    reassembler.reset_chain(latest_rx_frame_id);
                    repair.reset();
                    *rx_metrics.last_idr_request.lock() = Some(Instant::now());
                    decoded_queue.clear();
                    raw_frame_queue_rx.state.lock().0.clear();
                    order = DecodeOrder::default();
                    window = ReceiveWindow::default();
                    previous_complete = None;
                    sequence_gaps = 0;
                    nack_sent_window = 0;
                    need_idr = true;
                }
                let rtt_us = current_rtt_stats.load(Ordering::Relaxed);
                let now = Instant::now();
                if repair.expire(now, &mut order, &reassembler, rtt_us) {
                    need_idr = true;
                }
                if nack_enabled {
                    let feedback = repair::Feedback {
                        latest: latest_rx_frame_id,
                        rtt_us,
                        jitter_us: window.jitter_us as u32,
                        decode_us: rx_metrics.decode_us.load(Ordering::Relaxed),
                    };
                    need_idr |= repair.poll(
                        now,
                        &order,
                        &mut reassembler,
                        feedback,
                        |frame_id, missing| {
                            nack_sent_window =
                                nack_sent_window.saturating_add(missing.len() as u32);
                            let _ = control_cmd_tx_rx.send(ControlMessage::Nack {
                                session_id,
                                frame_id,
                                missing_packet_indices: missing,
                            });
                        },
                    );
                }
                if let Some(reason) = startup_refresh.request(now, order.last.is_none(), need_idr) {
                    try_send_keyframe_request(
                        &rx_metrics.last_idr_request,
                        &control_cmd_tx_rx,
                        session_id,
                        rtt_us,
                        reason,
                        now,
                    );
                }
                if last_punch_sent.elapsed() >= Duration::from_millis(500) {
                    let _ = video_socket_task.send_to(punch_bytes, host_video_addr);
                    last_punch_sent = Instant::now();
                }

                if last_stats_sent.elapsed() >= Duration::from_millis(1000) {
                    let (packets_lost_window, repaired_pkts, total_pkts) =
                        reassembler.take_loss_counts();
                    let elapsed = last_stats_sent.elapsed();
                    let kbps = window.take_kbps(elapsed);
                    let completed_reads = std::mem::take(&mut reads);
                    let (video_kbps, audio_kbps) = completed_reads.rates(elapsed);
                    let decoded = decoded_queue.decoded.swap(0, Ordering::Relaxed);
                    let evicted = decoded_queue.evicted.swap(0, Ordering::Relaxed);
                    let presented = rx_metrics.presented.swap(0, Ordering::Relaxed);
                    rx_metrics.kbps.store(kbps, Ordering::Relaxed);
                    let render_latency_us = rx_metrics.render_us.swap(0, Ordering::Relaxed);
                    let fresh_rtt = feedback_heartbeat.lock().take_feedback(Instant::now());
                    let sent = std::mem::take(&mut *sent_nacks.lock());
                    let network = {
                        let mut sample = rx_metrics.network.lock();
                        sample.video_kbps = video_kbps;
                        sample.received_at = Some(Instant::now());
                        sample.audio_kbps = audio_kbps;
                        sample.audio_packets = completed_reads.audio_packets;
                        sample.audio_gap_ms = completed_reads.audio_gap_ms;
                        sample.assembled = completed_reads.assembled;
                        sample.decoded = decoded;
                        sample.evicted = evicted;
                        sample.presented = presented;
                        sample.render_us = render_latency_us;
                        sample.nacks = nack_sent_window;
                        sample.expected = total_pkts;
                        sample.invalid_media = completed_reads.invalid;
                        sample.accepted_media = completed_reads.accepted;
                        sample.missing = packets_lost_window;
                        sample.repaired = repaired_pkts;
                        sample.jitter_ms = window.jitter_us / 1000.;
                        *sample
                    };
                    let repair_stats = reassembler.take_repair_stats();
                    let inputs = raw_frame_queue_rx.inputs.swap(0, Ordering::Relaxed);
                    *rx_metrics.progress.lock() = health::Progress {
                        at: (window_epoch == active_epoch).then(Instant::now),
                        generation: active_epoch,
                        video: completed_reads.video_bytes > 0,
                        assembled: completed_reads.assembled,
                        inputs,
                        decoded,
                        presented,
                        missing: packets_lost_window,
                        nacks: nack_sent_window,
                        skipped: repair_stats.skipped,
                        waiting_idr: need_idr,
                        reference_gap: order.gap_since.is_some(),
                    };
                    window_epoch = active_epoch;
                    let repaired_inputs = raw_frame_queue_rx
                        .repaired_inputs
                        .swap(0, Ordering::Relaxed);
                    if let Some(writer) = &benchmark {
                        let mut sample = bench::Sample::collect(
                            &rx_metrics,
                            &sound_stats,
                            elapsed,
                            rtt_us,
                            &raw_frame_queue_rx,
                            &decoded_queue,
                        );
                        sample.audio_p99_us = audio_intervals.take(99);
                        sample.audio_age_ms =
                            previous_audio.map(|t| t.elapsed().as_millis() as u64);
                        sample.arrival_excess_max_us = window.arrival_excess_max_us.take();
                        sample.sequence_gaps = sequence_gaps;
                        sample.last_assembled_id = previous_complete;
                        sample.socket_errors = completed_reads.socket_errors;
                        sample.waiting_idr = u8::from(need_idr);
                        sample.pong_age_ms =
                            feedback_heartbeat.lock().last_pong().elapsed().as_millis() as u64;
                        sample.feedback_rtt_us = fresh_rtt;
                        sample.nack_sent = sent.requests;
                        sample.nack_indices_sent = sent.indices;
                        sample.repair_skipped = repair_stats.skipped;
                        sample.repair_late = repair_stats.late;
                        sample.repair_requests = repair_stats.requests;
                        sample.repair_unique = repair_stats.unique;
                        sample.repair_retries = repair_stats.retries;
                        sample.repair_assembled = repair_stats.assembled;
                        sample.repaired_inputs = repaired_inputs;
                        if writer.try_send(sample).is_err() {
                            tracing::warn!("Incomplete benchmark recording");
                            benchmark = None;
                        }
                    }
                    let gaps = std::mem::take(&mut sequence_gaps);
                    tracing::debug!(
                        kbps,
                        video_kbps,
                        audio_kbps,
                        audio_packets = completed_reads.audio_packets,
                        audio_gap_ms = completed_reads.audio_gap_ms,
                        assembled = completed_reads.assembled,
                        decoded,
                        evicted,
                        presented,
                        queue_ms = sound_stats.queue_ms.load(Ordering::Relaxed),
                        plc = sound_stats.concealed.load(Ordering::Relaxed),
                        audio_drops = sound_stats.dropped.load(Ordering::Relaxed),
                        underruns = sound_stats.underruns.load(Ordering::Relaxed),
                        audio_errors = sound_stats.decode_errors.load(Ordering::Relaxed),
                        audio_resets = sound_stats.discontinuities.load(Ordering::Relaxed),
                        gaps,
                        accepted_media = completed_reads.accepted,
                        invalid_media = completed_reads.invalid,
                        socket_errors = completed_reads.socket_errors,
                        missing = packets_lost_window,
                        ?repair_stats,
                        repaired_inputs,
                        repaired = repaired_pkts,
                        nack_sent = sent.requests,
                        nack_indices_sent = sent.indices,
                        expected = total_pkts,
                        jitter_us = window.jitter_us,
                        "video receive"
                    );
                    let loss_rate = if total_pkts >= 20 {
                        (packets_lost_window as f32 / total_pkts as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let _ = control_cmd_tx_rx.send(client_stats(
                        session_id,
                        &network,
                        fresh_rtt,
                        rx_metrics.decode_us.swap(0, Ordering::Relaxed),
                        loss_rate,
                    ));
                    probe_sequence += 1;
                    let limit = adaptive
                        .as_mut()
                        .map(|ctl| ctl.observe(&network, loss_rate, fresh_rtt));
                    let _ = control_cmd_tx_rx.send(ControlMessage::StreamProbe {
                        session_id,
                        sequence: probe_sequence,
                        limit,
                    });
                    nack_sent_window = 0;
                    last_stats_sent = Instant::now();
                }

                match video_socket_task.recv_from_with_wire_len(&mut buf) {
                    Ok((len, src, wire_len)) => {
                        reads.accepted += 1;
                        if src.ip() != host_ctrl_addr.ip() {
                            continue;
                        }

                        if len < core_protocol::DatagramHeader::SIZE
                            || buf[0] == core_protocol::MSG_TYPE_CONTROL
                        {
                            continue;
                        }

                        let (hdr, payload) = match core_protocol::DatagramHeader::parse(&buf[..len])
                        {
                            Ok(res) => res,
                            Err(_) => continue,
                        };

                        if hdr.get_session_id() != session_id {
                            continue;
                        }

                        if hdr.is_hole_punch() {
                            continue;
                        }

                        if matches!(
                            hdr.get_channel(),
                            Ok(core_protocol::ChannelId::AudioHostToClient)
                        ) {
                            let received = Instant::now();
                            if benchmark.is_some() {
                                if let Some(at) = previous_audio {
                                    audio_intervals.record(received.duration_since(at));
                                }
                            }
                            reads.audio(wire_len, &mut previous_audio, received);
                            if let Some(ref player) = audio_player_task {
                                player.packets.push(hdr, payload, received);
                            }
                            continue;
                        }

                        if !matches!(hdr.get_channel(), Ok(core_protocol::ChannelId::Video)) {
                            continue;
                        }
                        reads.video_bytes += wire_len as u64;
                        let pkt_fid = hdr.get_frame_id();
                        let pkt_idx = hdr.get_packet_index();
                        let total_pkts = hdr.get_total_packets();
                        if total_pkts == 0
                            || total_pkts > FrameReassembler::MAX_PACKETS_PER_FRAME
                            || pkt_idx >= total_pkts
                            || pkt_idx.checked_add(1).is_none()
                        {
                            continue;
                        }

                        latest_rx_frame_id = Some(match latest_rx_frame_id {
                            Some(prev) if !core_transport::is_newer_frame(pkt_fid, prev) => prev,
                            _ => pkt_fid,
                        });

                        let datagram = &buf[..len];
                        if let Ok(Some(assembled_frame)) = reassembler.process_packet(datagram) {
                            for data in returned.try_iter() {
                                reassembler.recycle_frame_buffer(data);
                            }
                            let fid = assembled_frame.frame_id;
                            if previous_complete
                                .is_none_or(|old| core_transport::is_newer_frame(fid, old))
                            {
                                if let Some(old) = previous_complete {
                                    sequence_gaps += u64::from(fid.wrapping_sub(old) - 1);
                                }
                                previous_complete = Some(fid);
                            }
                            reads.assembled += 1;
                            let assembled_at = Instant::now();
                            rx_metrics.assembled_gap.record(assembled_at);
                            window.complete(
                                assembled_frame.timestamp_us,
                                assembled_at,
                                assembled_frame.data.len(),
                            );
                            tracing::trace!(
                                frame_id = fid,
                                pts_us = assembled_frame.timestamp_us,
                                "reassembled"
                            );
                            if assembled_frame.is_keyframe
                                && order
                                    .last
                                    .is_none_or(|last| core_transport::is_newer_frame(fid, last))
                            {
                                need_idr = false;
                            }
                            need_idr |= order.receive(assembled_frame, Instant::now(), |frame| {
                                raw_frame_queue_rx.push(DecoderInput {
                                    recycle: Some(recycle.clone()),
                                    frame,
                                    recovery_epoch: active_epoch,
                                })
                            });
                            if let Some(last) = order.last {
                                reassembler.delivered_through(last);
                            }
                        }
                    }
                    Err(e) if !reads.needs_backoff(e.kind()) => {}
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        });
    if let Err(error) = receiver {
        is_running.store(false, Ordering::Release);
        cancel_notify.notify_waiters();
        raw_frame_queue.close();
        handshake.release(session_id, "receiver_start_failed").await;
        return Err(format!("Не удалось запустить видеоприемник: {error}"));
    }

    let refresh_1to1 = if display.2 > 0 {
        display.2
    } else {
        target_fps.max(60)
    };

    let session = StreamingSession {
        pending_presentation: None,
        startup: StartupTiming {
            started,
            prepared,
            reply_at,
            decoder_ready,
        },
        tasks,
        _decoder: worker,
        receiver: receiver.ok(),
        _timer: core_transport::ScopedTimerPeriod::set(1),
        heartbeat,
        recovery_epoch,
        input_suspended,
        recovery,
        session_id,
        input_tx,
        control_tx: control_cmd_tx,
        frame_queue,
        raw_frame_queue,
        buf_pool_tx: buf_pool_tx_session,
        device_reset_tx,
        initial_probe: Arc::downgrade(&probe),
        is_running,
        cancel_notify,
        current_rtt_us,
        metrics,
        current_monitor_shared,
        display_mode_1to1: (display.0, display.1, refresh_1to1),
        privacy_display_state,
        microphone,
        sound,
        clipboard,
        transfer,
        cursor_state,
        disconnect_reason,
    };

    if profile.mic_auto_enable {
        session.toggle_mic();
    }

    Ok(session)
}

#[cfg(test)]
mod cursor_decompress_tests {
    use super::*;

    fn zstd_rle_frame(byte: u8, count: usize) -> Vec<u8> {
        let mut out = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
        let mut remaining = count;
        while remaining > 0 {
            let chunk = remaining.min(131_071);
            remaining -= chunk;
            let last = u32::from(remaining == 0);
            let header = last | (1 << 1) | ((chunk as u32) << 3);
            out.extend_from_slice(&header.to_le_bytes()[..3]);
            out.push(byte);
        }
        out
    }

    #[test]
    fn cursor_decompress_accepts_valid_shape() {
        let payload = zstd_rle_frame(0xAB, 2 * 2 * 4);
        let decoded = decompress_cursor_rgba(2, 2, &payload).unwrap();
        assert_eq!(decoded, vec![0xAB; 16]);

        let max_expected = usize::from(core_protocol::MAX_CURSOR_DIM)
            * usize::from(core_protocol::MAX_CURSOR_DIM)
            * 4;
        let max_payload = zstd_rle_frame(0x7F, max_expected);
        let max_decoded = decompress_cursor_rgba(
            core_protocol::MAX_CURSOR_DIM,
            core_protocol::MAX_CURSOR_DIM,
            &max_payload,
        )
        .unwrap();
        assert_eq!(max_decoded.len(), max_expected);
    }

    #[test]
    fn cursor_decompress_rejects_zip_bomb() {
        let bomb_small = zstd_rle_frame(0, 256 * 1024);
        assert!(bomb_small.len() < 32);
        let err = host_server::decompress_bounded_zstd(&bomb_small, 4).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds expected size"), "{err}");
        assert!(decompress_cursor_rgba(1, 1, &bomb_small).is_err());

        let max_expected = usize::from(core_protocol::MAX_CURSOR_DIM)
            * usize::from(core_protocol::MAX_CURSOR_DIM)
            * 4;
        let bomb_over_max = zstd_rle_frame(0, max_expected + 1);
        let err = host_server::decompress_bounded_zstd(&bomb_over_max, max_expected).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds expected size"), "{err}");
        assert!(decompress_cursor_rgba(
            core_protocol::MAX_CURSOR_DIM,
            core_protocol::MAX_CURSOR_DIM,
            &bomb_over_max,
        )
        .is_err());
    }

    #[test]
    fn cursor_decompress_rejects_length_mismatch_and_invalid_dims() {
        let short_payload = zstd_rle_frame(1, 15);
        let err = host_server::decompress_bounded_zstd(&short_payload, 16).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("length mismatch"), "{err}");
        assert!(decompress_cursor_rgba(2, 2, &short_payload).is_err());

        let long_payload = zstd_rle_frame(1, 17);
        let err = host_server::decompress_bounded_zstd(&long_payload, 16).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds expected size"), "{err}");
        assert!(decompress_cursor_rgba(2, 2, &long_payload).is_err());

        assert!(decompress_cursor_rgba(2, 2, &[0xFF, 0x00, 0x01]).is_err());
        assert!(decompress_cursor_rgba(0, 2, &zstd_rle_frame(1, 4)).is_err());
        assert!(decompress_cursor_rgba(
            core_protocol::MAX_CURSOR_DIM + 1,
            1,
            &zstd_rle_frame(1, 4)
        )
        .is_err());
    }
}
