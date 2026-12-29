use std::time::{Duration, Instant};

const MAX_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug)]
pub struct DeliveryReport {
    pub rtt_us: u32,
    pub jitter_us: u32,
    pub loss: f32,
    pub repaired: u32,
    pub sent: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DelaySignal {
    #[default]
    Normal,
    Stale,
    Hold,
    Spike,
    Rising,
    Elevated,
    RouteShift,
}

#[derive(Clone, Default)]
pub(super) struct Trend {
    last: Option<Instant>,
    pub(super) stable_windows: u8,
    previous: Option<u32>,
    previous_rate: Option<u32>,
    rising: u8,
    plateau: Option<(u32, u32, u8)>,
}

impl Trend {
    pub(super) fn can_raise_resolution(&self, now: Instant) -> bool {
        self.stable_windows >= 3
            && self
                .last
                .is_some_and(|last| now.saturating_duration_since(last) <= MAX_INTERVAL)
    }

    pub(super) fn observe(
        &mut self,
        report: DeliveryReport,
        now: Instant,
        baseline: u32,
        threshold: u32,
        rate: u32,
        enabled: bool,
    ) -> DelaySignal {
        let interval = self
            .last
            .replace(now)
            .map(|t| now.saturating_duration_since(t));
        if report.rtt_us == 0
            || !report.loss.is_finite()
            || interval.is_some_and(|dt| !(Duration::from_millis(500)..=MAX_INTERVAL).contains(&dt))
        {
            self.reset();
            return DelaySignal::Stale;
        }
        if !enabled || report.sent < 50 {
            self.reset();
            return DelaySignal::Normal;
        }
        let rtt = report.rtt_us;
        let excess = rtt.saturating_sub(baseline);
        let previous = self.previous.replace(rtt).unwrap_or(rtt);
        let increased = self
            .previous_rate
            .replace(rate)
            .is_some_and(|last| rate > last);
        let step = (threshold / 8).max(1);
        let quiet = (0.0..0.005).contains(&report.loss)
            && report.repaired <= 2
            && report.jitter_us <= 8_000;
        if !quiet || excess <= threshold {
            self.plateau = None;
        }
        if let Some((anchor, initial, count)) = &mut self.plateau {
            if anchor.abs_diff(rtt) <= step {
                *count += 1;
                if *count >= 6 && rate < *initial {
                    self.reset();
                    return DelaySignal::RouteShift;
                }
                if *count >= 8 {
                    self.plateau = None;
                }
            } else {
                self.plateau = None;
            }
        }
        let delta = rtt.saturating_sub(previous);
        if quiet
            && delta > threshold
            && self.rising == 0
            && previous <= baseline.saturating_add(threshold / 2)
        {
            self.plateau = Some((rtt, rate, 1));
            return if increased {
                DelaySignal::Elevated
            } else {
                DelaySignal::Spike
            };
        }
        self.rising = if delta >= step {
            self.rising.saturating_add(1)
        } else {
            0
        };
        if self.rising >= 2 && excess >= threshold / 2 {
            DelaySignal::Rising
        } else if excess > threshold
            && previous > baseline.saturating_add(threshold)
            && rtt.saturating_add(step) >= previous
        {
            DelaySignal::Elevated
        } else if report.jitter_us >= 30_000
            || excess > threshold
            || (self.rising > 0 && excess >= threshold / 3)
        {
            DelaySignal::Hold
        } else {
            DelaySignal::Normal
        }
    }

    fn reset(&mut self) {
        self.previous = None;
        self.previous_rate = None;
        self.rising = 0;
        self.plateau = None;
    }
}
