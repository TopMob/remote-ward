use core_protocol::StreamSize;

/// One observation per stats window. Empty desktops carry no loss signal.
pub(super) struct AdaptiveResolution {
    ceiling: StreamSize,
    limit: StreamSize,
    poor: u8,
    good: u8,
    settle: u8,
    probation: u8,
    recovery_windows: u8,
}

impl AdaptiveResolution {
    pub(super) fn new(ceiling: StreamSize) -> Self {
        Self {
            ceiling,
            limit: ceiling,
            poor: 0,
            good: 0,
            settle: 0,
            probation: 0,
            recovery_windows: 12,
        }
    }

    pub(super) fn observe(&mut self, packets: u64, loss: f32, jitter_us: u32) -> StreamSize {
        use StreamSize::*;
        if self.settle > 0 || packets < 20 {
            self.settle = self.settle.saturating_sub(1);
            self.poor = 0;
            self.good = 0;
            return self.limit;
        }
        let poor = loss >= 0.03 || jitter_us >= 30_000;
        let good = loss <= 0.003 && jitter_us <= 8_000;
        self.poor = if poor { self.poor.saturating_add(1) } else { 0 };
        self.good = if good { self.good.saturating_add(1) } else { 0 };
        let next = match self.limit {
            Native if self.poor >= 3 => P720,
            P720 if self.poor >= 3 => P540,
            P540 if self.good >= self.recovery_windows && self.ceiling != P540 => P720,
            P720 if self.good >= self.recovery_windows && self.ceiling == Native => Native,
            current => current,
        };
        if next != self.limit {
            if poor {
                if self.probation > 0 {
                    self.recovery_windows = (self.recovery_windows * 2).min(96);
                }
                self.probation = 0;
            } else {
                self.probation = 12;
            }
            self.limit = next;
            self.settle = 5;
            self.poor = 0;
            self.good = 0;
        } else if self.probation > 0 {
            self.probation -= 1;
            if self.probation == 0 {
                self.recovery_windows = 12;
            }
        }
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StreamSize::*;

    #[test]
    fn failed_upgrade_needs_longer_stability_before_retry() {
        let mut ctl = AdaptiveResolution::new(P720);
        for _ in 0..3 {
            ctl.observe(500, 0.06, 0);
        }
        assert_eq!(ctl.limit, P540);
        for wait in [12, 24, 48, 96] {
            for _ in 1..5 + wait {
                assert_eq!(ctl.observe(500, 0., 0), P540);
            }
            assert_eq!(ctl.observe(500, 0., 0), P720);
            for _ in 0..8 {
                ctl.observe(500, 0.06, 0);
            }
            assert_eq!(ctl.limit, P540);
        }
        for _ in 0..120 {
            ctl.observe(500, 0., 0);
        }
        assert_eq!(ctl.limit, P720);
        assert_eq!(ctl.recovery_windows, 12);
    }

    #[test]
    fn sustained_loss_then_slow_recovery_respects_ceiling() {
        for ceiling in [Native, P720, P540] {
            let mut ctl = AdaptiveResolution::new(ceiling);
            for _ in 0..2 {
                assert_eq!(ctl.observe(100, 0.1, 0), ceiling);
            }
            assert_eq!(ctl.observe(0, 0., 0), ceiling);
            for _ in 0..3 {
                ctl.observe(100, 0.04, 0);
            }
            assert_eq!(ctl.limit, if ceiling == Native { P720 } else { P540 });
            for _ in 0..8 {
                ctl.observe(100, 0., 35_000);
            }
            assert_eq!(ctl.limit, P540);
            for _ in 0..11 {
                assert_eq!(ctl.observe(100, 0., 0), P540);
            }
            for _ in 0..60 {
                ctl.observe(100, 0., 0);
            }
            assert_eq!(ctl.limit, ceiling);
        }
    }
}
