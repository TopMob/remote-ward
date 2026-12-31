use super::{supervisor, ServerState};
use crate::bench;
use parking_lot::Mutex;
use std::sync::{atomic::Ordering, mpsc::SyncSender};
use std::time::{Duration, Instant};

#[derive(Default, serde::Serialize)]
pub(super) struct Sample {
    end_ms: u64,
    interval_us: u64,
    target_fps: u32,
    capture_limit_fps: u32,
    target_kbps: u32,
    video_budget_kbps: u32,
    audio_enabled: bool,
    pub captured: u32,
    pub capture_age_max_us: u32,
    pub encoder_busy: u32,
    pub encode_errors: u32,
    pub encoded: u32,
    pub encoded_bytes: u64,
    pub encode_max_us: u64,
    pub keyframes: u32,
    pub queue_discards: u32,
    pub queue_overflows: u32,
    pub queue_max_us: u64,
    pub send_max_us: u64,
    pub video_sent: u32,
    pub video_send_errors: u32,
    pub last_sent_id: Option<u32>,
    pub audio_chunks: u32,
    pub audio_sent: u32,
    pub audio_send_errors: u32,
    audio_send_gap_max_us: Option<u64>,
}

struct Window {
    sid: u64,
    start: Instant,
    last_audio: Option<Instant>,
    sample: Sample,
}

impl Window {
    fn new(sid: u64, start: Instant) -> Self {
        Self {
            sid,
            start,
            last_audio: None,
            sample: Sample::default(),
        }
    }

    fn take(&mut self, now: Instant) -> Option<Sample> {
        let elapsed = now.duration_since(self.start);
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        self.start = now;
        let mut sample = std::mem::take(&mut self.sample);
        sample.interval_us = elapsed.as_micros() as u64;
        sample.end_ms = bench::now_ms();
        Some(sample)
    }

    fn sent_audio(&mut self, now: Instant) {
        self.sample.audio_sent += 1;
        if let Some(last) = self.last_audio.replace(now) {
            let gap = now.duration_since(last).as_micros() as u64;
            self.sample.audio_send_gap_max_us = self.sample.audio_send_gap_max_us.max(Some(gap));
        }
    }
}

#[derive(Default)]
pub(super) struct Counters(Mutex<Option<Window>>);

impl ServerState {
    fn observe(&self, sid: u64, event: impl FnOnce(&mut Window)) {
        if let Some(counters) = &self.diagnostics {
            let mut slot = counters.0.lock();
            if sid == 0 || self.session_id.load(Ordering::Acquire) != sid {
                return;
            }
            if slot.as_ref().is_some_and(|w| w.sid != sid) {
                *slot = None;
            }
            event(slot.get_or_insert_with(|| Window::new(sid, Instant::now())));
        }
    }

    pub(super) fn measure(&self, sid: u64, event: impl FnOnce(&mut Sample)) {
        self.observe(sid, |w| event(&mut w.sample));
    }

    pub(super) fn measure_audio(&self, sid: u64, sent: bool) {
        self.observe(sid, |w| {
            if sent {
                w.sent_audio(Instant::now());
            } else {
                w.sample.audio_send_errors += 1;
            }
        });
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    sid: u64,
    writer: Option<SyncSender<Sample>>,
}

impl Recorder {
    pub fn poll(&mut self, state: &ServerState, sid: u64, capture_limit: u32) {
        if state.diagnostics.is_none() {
            return;
        }
        if self.sid != sid {
            self.sid = sid;
            self.writer = if sid == 0 {
                None
            } else {
                bench::start(bench::Role::Host)
            };
        }
        let Some(writer) = &self.writer else {
            return;
        };
        let mut completed = None;
        state.observe(sid, |w| completed = w.take(Instant::now()));
        if let Some(mut sample) = completed {
            sample.capture_limit_fps = capture_limit;
            sample.target_fps = state.target_fps.load(Ordering::Relaxed);
            sample.target_kbps = state.target_bitrate_kbps.load(Ordering::Relaxed);
            sample.video_budget_kbps = supervisor::video_budget(state);
            sample.audio_enabled = state.host_audio_enabled.load(Ordering::Relaxed);
            if writer.try_send(sample).is_err() {
                tracing::warn!("Incomplete host benchmark recording");
                self.writer = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_window_resets_counts_and_preserves_audio_clock() {
        let t = Instant::now();
        let mut w = Window::new(123, t);
        w.sample.queue_discards = 5;
        w.sent_audio(t + Duration::from_millis(980));
        assert!(w.take(t + Duration::from_millis(999)).is_none());
        let first = w.take(t + Duration::from_secs(1)).unwrap();
        assert_eq!((first.queue_discards, first.audio_sent), (5, 1));
        assert!(!serde_json::to_value(first)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("sid"));
        w.sent_audio(t + Duration::from_millis(1050));
        let next = w.take(t + Duration::from_millis(2100)).unwrap();
        assert_eq!(
            (next.queue_discards, next.audio_sent, next.interval_us),
            (0, 1, 1_100_000)
        );
        assert_eq!(next.audio_send_gap_max_us, Some(70_000));
    }
}
