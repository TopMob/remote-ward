use core_protocol::StreamSize;

/// One observation per stats window. Empty desktops carry no loss signal.
pub(super) struct AdaptiveResolution {
    ceiling: StreamSize,
    limit: StreamSize,
    poor: u8,
    good: u8,
    settle: u8,
}

impl AdaptiveResolution {
    pub(super) fn new(ceiling: StreamSize) -> Self {
        Self {
            ceiling,
            limit: ceiling,
            poor: 0,
            good: 0,
            settle: 0,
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
            P540 if self.good >= 12 && self.ceiling != P540 => P720,
            P720 if self.good >= 12 && self.ceiling == Native => Native,
            current => current,
        };
        if next != self.limit {
            self.limit = next;
            self.settle = 5;
            self.poor = 0;
            self.good = 0;
        }
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StreamSize::*;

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
