use super::{Duration, Instant, Settings};

const WINDOW: Duration = Duration::from_millis(500);
const MIN_SCALE: f64 = 0.125;

#[derive(Default)]
struct Window {
    start: Option<Instant>,
    bits: u64,
    budget: f64,
    largest_excess: f64,
    frames: u32,
}

pub(super) struct RateFeedback {
    scale: f64,
    window: Window,
    previous_overrun: bool,
    low_windows: u8,
}

impl Default for RateFeedback {
    fn default() -> Self {
        Self {
            scale: 1.0,
            window: Window::default(),
            previous_overrun: false,
            low_windows: 0,
        }
    }
}

impl RateFeedback {
    pub fn adjusted(&self, mut settings: Settings) -> Settings {
        settings.bitrate_kbps = (f64::from(settings.bitrate_kbps) * self.scale)
            .round()
            .max(1.) as u32;
        settings
    }

    pub fn observe(&mut self, now: Instant, bytes: usize, target: Settings) {
        let w = &mut self.window;
        let elapsed = now.saturating_duration_since(*w.start.get_or_insert(now));
        let bits = bytes as u64 * 8;
        let allowance = f64::from(target.bitrate_kbps) * 1000. / f64::from(target.fps);
        w.frames += 1;
        w.bits += bits;
        w.budget += allowance;
        w.largest_excess = w.largest_excess.max(bits as f64 - allowance);
        if elapsed < WINDOW {
            return;
        }
        let w = std::mem::take(w);
        let coverage = f64::from(w.frames) / (elapsed.as_secs_f64() * f64::from(target.fps));
        if coverage < 0.5 {
            self.previous_overrun = false;
            self.low_windows = 0;
            return;
        }
        let ratio = (w.bits as f64 - w.largest_excess) / w.budget * coverage.min(1.);
        if ratio > 1.10 {
            self.low_windows = 0;
            if self.previous_overrun {
                self.scale = (self.scale / ratio.min(2.)).max(MIN_SCALE);
                self.previous_overrun = false;
            } else {
                self.previous_overrun = true;
            }
        } else {
            self.previous_overrun = false;
            if self.scale < 1. && ratio < 0.80 && coverage >= 0.9 {
                self.low_windows += 1;
                if self.low_windows == 4 {
                    self.scale = (self.scale * 1.10).min(1.);
                    self.low_windows = 0;
                }
            } else {
                self.low_windows = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::VideoCodec;

    fn run(multiplier: f64, fps: u32, sparse: bool) -> u32 {
        let mut feedback = RateFeedback::default();
        let mut target = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 20_000,
            fps,
        };
        let start = Instant::now();
        for i in 0..fps * 4 {
            if i == fps * 2 {
                target.bitrate_kbps = 12_000;
            }
            let rate = feedback.adjusted(target).bitrate_kbps;
            let size = (f64::from(rate) * 125. * multiplier / f64::from(fps)) as usize;
            let spike = if i == 1 { 800_000 } else { 0 };
            feedback.observe(
                start
                    + Duration::from_secs_f64(
                        f64::from(i) / if sparse { 4. } else { f64::from(fps) },
                    ),
                size + spike,
                target,
            );
        }
        feedback.adjusted(target).bitrate_kbps
    }

    #[test]
    fn limits_persistent_overshoot_and_recovers_without_exceeding_target() {
        let target = Settings {
            codec: VideoCodec::HEVC,
            bitrate_kbps: 8_000,
            fps: 60,
        };
        let mut feedback = RateFeedback::default();
        let start = Instant::now();
        for i in 0..360 {
            feedback.observe(
                start + Duration::from_secs_f64(i as f64 / 60.),
                150_000,
                target,
            );
        }
        assert_eq!(feedback.adjusted(target).bitrate_kbps, 1_000);
        for i in 360..3600 {
            feedback.observe(start + Duration::from_secs_f64(i as f64 / 60.), 500, target);
        }
        assert_eq!(feedback.adjusted(target).bitrate_kbps, target.bitrate_kbps);
    }

    #[test]
    fn follows_measured_output_across_rate_changes() {
        for fps in [24, 30, 45, 60, 120, 144] {
            assert_eq!(run(1., fps, false), 12_000);
            assert_eq!(run(2., fps, true), 12_000);
            assert!((5900..=6400).contains(&run(2., fps, false)));
        }
    }
}
