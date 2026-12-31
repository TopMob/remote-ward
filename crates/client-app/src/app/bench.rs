use super::*;
use host_server::bench::{now_ms, Role};
pub(super) fn start() -> Option<std::sync::mpsc::SyncSender<Sample>> {
    host_server::bench::start(Role::Client)
}

#[derive(Default)]
pub(super) struct Timings(Vec<u32>);

impl Timings {
    const LIMIT: usize = 8192;

    pub fn record(&mut self, elapsed: Duration) {
        if self.0.len() <= Self::LIMIT {
            self.0
                .push(elapsed.as_micros().min(u32::MAX as u128) as u32);
        }
    }

    pub fn take(&mut self, pct: usize) -> Option<u32> {
        let len = self.0.len();
        let value = (1..=Self::LIMIT).contains(&len).then(|| {
            let rank = (len * pct).div_ceil(100) - 1;
            *self.0.select_nth_unstable(rank).1
        });
        self.0.clear();
        value
    }
}

pub(super) struct FrameGap {
    start: Option<Instant>,
    previous: AtomicU64,
    max: AtomicU64,
}

impl Default for FrameGap {
    fn default() -> Self {
        Self {
            start: std::env::var_os("REMOTE_WARD_BENCH_DIR").map(|_| Instant::now()),
            previous: AtomicU64::default(),
            max: AtomicU64::default(),
        }
    }
}

impl FrameGap {
    pub fn record(&self, now: Instant) {
        if let Some(start) = self.start {
            let at = now.saturating_duration_since(start).as_micros() as u64 + 1;
            let previous = self.previous.swap(at, Ordering::Relaxed);
            if previous != 0 {
                self.max
                    .fetch_max(at.saturating_sub(previous) + 1, Ordering::Relaxed);
            }
        }
    }

    fn take(&self) -> Option<u64> {
        self.max.swap(0, Ordering::Relaxed).checked_sub(1)
    }
}

pub(super) struct QueueAge {
    enabled: bool,
    max_us: AtomicU64,
}

impl QueueAge {
    pub fn new() -> Self {
        Self {
            enabled: std::env::var_os("REMOTE_WARD_BENCH_DIR").is_some(),
            max_us: AtomicU64::default(),
        }
    }

    pub fn timestamp(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    pub fn observe(&self, queued_at: Option<Instant>) {
        if let Some(at) = queued_at {
            self.max_us
                .fetch_max(at.elapsed().as_micros() as u64 + 1, Ordering::Relaxed);
        }
    }

    pub fn take(&self) -> Option<u64> {
        self.max_us.swap(0, Ordering::Relaxed).checked_sub(1)
    }
}

#[derive(serde::Serialize)]
pub(super) struct Sample {
    pub end_ms: u64,
    pub interval_us: u64,
    pub startup_us: Option<u64>,
    pub rtt_us: Option<u32>,
    pub feedback_rtt_us: u32,
    pub jitter_us: u32,
    pub nack_sent: u32,
    pub nack_indices_sent: u32,
    pub assembled_gap_max_us: Option<u64>,
    pub decoded_gap_max_us: Option<u64>,
    pub presented_gap_max_us: Option<u64>,
    pub video_present_busy: u32,
    pub raw_max_us: Option<u64>,
    pub decoded_max_us: Option<u64>,
    pub codec: Option<VideoCodec>,
    pub width: u32,
    pub height: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub assembled: u32,
    pub decoded: u32,
    pub presented: u32,
    pub evicted: u32,
    pub missing: u64,
    pub repaired: u64,
    pub expected: u64,
    pub repair_skipped: u32,
    pub repair_late: u32,
    pub repair_requests: u32,
    pub repair_unique: u32,
    pub repair_retries: u32,
    pub repair_assembled: u32,
    pub repaired_inputs: u32,
    pub audio_gap_ms: u32,
    pub audio_age_ms: Option<u64>,
    pub audio_packets: u32,
    pub audio_enabled: u8,
    pub audio_ready: u8,
    pub audio_confirmed: u8,
    pub audio_queue_min_ms: Option<u32>,
    pub audio_queue_max_ms: Option<u32>,
    pub playback_gap_max_us: Option<u64>,
    pub audio_decode_errors: u32,
    pub audio_resets: u32,
    pub output_restarts: u32,
    pub output_errors: u32,
    pub arrival_excess_max_us: Option<u64>,
    pub sequence_gaps: u64,
    pub last_assembled_id: Option<u32>,
    pub socket_errors: u64,
    pub invalid_media: u64,
    pub waiting_idr: u8,
    pub unreachable: u32,
    pub refreshing: u32,
    pub view_interrupted: u8,
    pub pong_age_ms: u64,
    pub host_report_age_ms: Option<u64>,
    pub capture_us: u32,
    pub encode_us: u32,
    pub decode_us: u32,
    pub render_us: u32,
    pub audio_p99_us: Option<u32>,
    pub input_p95_us: Option<u32>,
    pub plc: u32,
    pub underruns: u32,
    pub audio_drops: u32,
}

impl Sample {
    pub fn collect(
        metrics: &VideoMetrics,
        audio: &crate::audio_player::Sound,
        elapsed: Duration,
        rtt_us: u32,
        raw: &RawFrameQueue,
        decoded: &DecodedFrameQueue,
    ) -> Self {
        let n = *metrics.network.lock();
        let startup = metrics.startup_us.load(Ordering::Relaxed);
        let playback = audio
            .playback_window
            .as_ref()
            .map(|w| std::mem::take(&mut *w.lock()))
            .unwrap_or_default();
        Self {
            end_ms: now_ms(),
            interval_us: elapsed.as_micros() as u64,
            startup_us: (startup > 0).then_some(startup),
            rtt_us: (rtt_us > 0).then_some(rtt_us),
            feedback_rtt_us: 0,
            jitter_us: (n.jitter_ms * 1000.).round() as u32,
            nack_sent: 0,
            nack_indices_sent: 0,
            assembled_gap_max_us: metrics.assembled_gap.take(),
            decoded_gap_max_us: decoded.gap.take(),
            presented_gap_max_us: metrics.presented_gap.take(),
            video_present_busy: metrics.video_present_busy.swap(0, Ordering::Relaxed),
            raw_max_us: raw.age.take(),
            decoded_max_us: decoded.age.take(),
            codec: n.codec,
            width: n.dimensions.0,
            height: n.dimensions.1,
            video_kbps: n.video_kbps,
            audio_kbps: n.audio_kbps,
            assembled: n.assembled,
            decoded: n.decoded,
            presented: n.presented,
            evicted: n.evicted,
            missing: n.missing,
            repaired: n.repaired,
            expected: n.expected,
            repair_skipped: 0,
            repair_late: 0,
            repair_requests: 0,
            repair_unique: 0,
            repair_retries: 0,
            repair_assembled: 0,
            repaired_inputs: 0,
            audio_gap_ms: n.audio_gap_ms,
            audio_age_ms: None,
            audio_packets: n.audio_packets,
            audio_enabled: audio.enabled.load(Ordering::Relaxed).into(),
            audio_ready: audio.ready.load(Ordering::Relaxed).into(),
            audio_confirmed: audio.confirmed.load(Ordering::Relaxed).into(),
            audio_queue_min_ms: playback.min_ms,
            audio_queue_max_ms: playback.max_ms,
            playback_gap_max_us: playback.gap_us,
            audio_decode_errors: audio.decode_errors.load(Ordering::Relaxed),
            audio_resets: audio.discontinuities.load(Ordering::Relaxed),
            output_restarts: audio.output_restarts.load(Ordering::Relaxed),
            output_errors: audio.output_errors.load(Ordering::Relaxed),
            arrival_excess_max_us: None,
            sequence_gaps: 0,
            last_assembled_id: None,
            socket_errors: 0,
            invalid_media: n.invalid_media,
            waiting_idr: 0,
            unreachable: metrics.unreachable.swap(0, Ordering::Relaxed),
            refreshing: metrics.refreshing.swap(0, Ordering::Relaxed),
            view_interrupted: metrics
                .view_interrupted
                .swap(false, Ordering::Relaxed)
                .into(),
            pong_age_ms: 0,
            host_report_age_ms: n.reported_at.map(|t| t.elapsed().as_millis() as u64),
            capture_us: n.capture_us,
            encode_us: n.encode_us,
            decode_us: metrics.decode_us.load(Ordering::Relaxed),
            render_us: n.render_us,
            audio_p99_us: None,
            input_p95_us: metrics.input_wait.lock().take(95),
            plc: audio.concealed.load(Ordering::Relaxed),
            underruns: audio.underruns.load(Ordering::Relaxed),
            audio_drops: audio.dropped.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_gaps_keep_the_previous_frame_across_windows() {
        let start = Instant::now();
        let gap = FrameGap {
            start: Some(start),
            ..Default::default()
        };
        gap.record(start);
        assert_eq!(gap.take(), None);
        gap.record(start + Duration::from_micros(33_333));
        gap.record(start + Duration::from_micros(50_000));
        assert_eq!(gap.take(), Some(33_333));
        assert_eq!(gap.take(), None);
        gap.record(start + Duration::from_micros(66_667));
        assert_eq!(gap.take(), Some(16_667));
    }

    #[test]
    fn benchmark_window_is_local_and_resets() {
        let metrics = VideoMetrics::default();
        metrics.startup_us.store(55_000, Ordering::Relaxed);
        metrics.network.lock().repaired = 4;
        let raw = RawFrameQueue::new(1);
        let decoded = DecodedFrameQueue::new(2, crossbeam_channel::bounded(1).0);
        raw.age
            .observe(Some(Instant::now() - Duration::from_millis(5)));
        let sample = Sample::collect(
            &metrics,
            &Default::default(),
            Duration::from_secs(1),
            0,
            &raw,
            &decoded,
        );
        assert!(sample.raw_max_us.unwrap() >= 5000);
        assert_eq!(raw.age.take(), None);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tx.send(sample).unwrap();
        drop(tx);
        let mut output = Vec::new();
        host_server::bench::write_samples(&mut output, rx).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(record["interval_us"], 1_000_000);
        assert_eq!(record["startup_us"], 55_000);
        assert_eq!(record["repaired"], 4);
        assert!(record["rtt_us"].is_null());
        assert!(record["decoded_max_us"].is_null());
        assert!(record
            .as_object()
            .unwrap()
            .values()
            .all(|v| v.is_number() || v.is_null()));
    }

    #[test]
    fn arrival_excess_ignores_static_desktop_and_reordered_pts() {
        let start = Instant::now();
        let mut window = ReceiveWindow::default();
        window.complete(1, start, 1);
        window.complete(5_000_001, start + Duration::from_secs(5), 1);
        assert_eq!(window.arrival_excess_max_us.take(), Some(0));
        window.complete(3, start + Duration::from_millis(5040), 1);
        window.complete(5_010_001, start + Duration::from_millis(5060), 1);
        assert_eq!(window.arrival_excess_max_us.take(), Some(50_000));
    }

    #[test]
    fn benchmark_timing_rank_and_overflow() {
        let mut times = Timings::default();
        for n in (1..=100).rev() {
            times.record(Duration::from_micros(n));
        }
        assert_eq!(times.take(95), Some(95));
        assert_eq!(times.take(99), None);
        for _ in 0..=Timings::LIMIT {
            times.record(Duration::ZERO);
        }
        assert_eq!(times.take(95), None);
    }
}
