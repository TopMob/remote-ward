use super::*;

pub(super) struct RepairPolicy {
    fps: u32,
    extended: bool,
    last_poll: Option<Instant>,
    decode_us: u32,
}

impl RepairPolicy {
    pub fn new(fps: u32, extended: bool) -> Self {
        Self {
            fps: fps.clamp(core_protocol::MIN_FPS, core_protocol::MAX_FPS),
            extended,
            last_poll: None,
            decode_us: 2_000,
        }
    }

    pub fn max_age(&self, rtt_us: u32) -> Duration {
        Duration::from_millis(50).max(self.wait(rtt_us))
    }

    pub fn reset(&mut self) {
        self.last_poll = None;
        self.decode_us = 2_000;
    }

    fn wait(&self, rtt_us: u32) -> Duration {
        let normal = decode_order_wait_budget(if rtt_us == 0 { 10_000 } else { rtt_us });
        let queue_us = DECODE_ORDER_MAX_PENDING as u32 * 1_000_000 / self.fps;
        if self.extended && (35_000..=90_000).contains(&rtt_us) && rtt_us + 5_000 < queue_us {
            Duration::from_micros(u64::from(rtt_us) + 20_000)
        } else {
            normal
        }
    }

    pub fn expire(
        &self,
        now: Instant,
        order: &mut DecodeOrder,
        receiver: &FrameReassembler,
        rtt_us: u32,
    ) -> bool {
        if order.gap_since.is_none() {
            return false;
        }
        let partial = order
            .next_expected()
            .is_some_and(|id| receiver.is_frame_pending(id))
            || receiver.has_pending_keyframe();
        order.expire(
            now,
            self.wait(rtt_us),
            decode_order_missing_budget(self.fps),
            partial,
        )
    }

    pub fn poll(
        &mut self,
        now: Instant,
        order: &DecodeOrder,
        receiver: &mut FrameReassembler,
        sample: Feedback,
        send: impl FnMut(u32, Vec<u16>),
    ) -> bool {
        if self
            .last_poll
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_millis(5))
        {
            return false;
        }
        self.last_poll = Some(now);
        if sample.decode_us != 0 {
            self.decode_us = sample.decode_us.clamp(1_000, 10_000);
        }
        let rtt_us = if sample.rtt_us == 0 {
            10_000
        } else {
            sample.rtt_us
        };
        let wait = self.wait(rtt_us);
        let assembly = self.max_age(rtt_us);
        receiver.set_max_frame_age(assembly);
        let expected = order.next_expected();
        let waiting_for_key = expected.is_none() && !receiver.has_pending_keyframe();
        let next_partial = expected.is_some_and(|id| receiver.is_frame_pending(id));
        let decode = Duration::from_micros(self.decode_us.into());
        let jitter = Duration::from_micros(sample.jitter_us.min(20_000).into());
        let reserve = decode + jitter.min(wait.saturating_sub(decode) / 2);
        let period = Duration::from_secs_f64(1.0 / f64::from(self.fps));
        let slots = DECODE_ORDER_MAX_PENDING.saturating_sub(order.pending.len()) as u32;
        let gap_age = order
            .gap_since
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        let queue = period * slots;
        receiver.schedule_repairs(
            now,
            sample.latest,
            Duration::from_micros(rtt_us.into()),
            |id, key, age| {
                if waiting_for_key && !key {
                    return Duration::ZERO;
                }
                let decoder = if !key && !next_partial && expected.is_some_and(|next| next != id) {
                    decode_order_missing_budget(self.fps).min(wait)
                } else {
                    wait
                };
                let remaining_queue =
                    queue.min((period * DECODE_ORDER_MAX_PENDING as u32).saturating_sub(age));
                assembly
                    .saturating_sub(age)
                    .min(decoder.saturating_sub(gap_age))
                    .min(remaining_queue)
                    .saturating_sub(reserve)
            },
            send,
        )
    }
}

#[derive(Default)]
pub(super) struct Feedback {
    pub latest: Option<u32>,
    pub rtt_us: u32,
    pub jitter_us: u32,
    pub decode_us: u32,
}
