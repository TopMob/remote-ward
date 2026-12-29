use super::*;
use core_transport::congestion::{DelaySignal, DeliveryReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Legacy,
    Shadow,
    Trend,
}

impl Mode {
    pub(super) fn configured() -> Self {
        match std::env::var("REMOTE_WARD_ABR").as_deref() {
            Ok("trend") => Self::Trend,
            Ok("legacy") => Self::Legacy,
            _ => Self::Shadow,
        }
    }

    pub(super) fn allow_size(self, state: &ServerState, size: StreamSize) -> bool {
        use StreamSize::*;
        self != Self::Trend
            || !matches!(
                (*state.stream_size.read(), size),
                (P540, P720 | Native) | (P720, Native)
            )
            || state.congestion.read().can_raise_resolution(Instant::now())
    }
}

pub(super) struct Feedback {
    mode: Mode,
    last: Option<(u64, u64)>,
    shadow: Option<CongestionController>,
}

impl Feedback {
    pub(super) fn new(mode: Mode) -> Self {
        Self {
            mode,
            last: None,
            shadow: None,
        }
    }

    pub(super) fn settings(&mut self, sid: u64, sequence: u64) {
        self.shadow = None;
        let previous = self
            .last
            .filter(|(id, _)| *id == sid)
            .map_or(0, |(_, seq)| seq);
        self.last = Some((sid, sequence.max(previous)));
    }

    pub(super) fn accept(
        &mut self,
        message: &ControlMessage,
        sequence: u64,
    ) -> Option<DeliveryReport> {
        let ControlMessage::ClientStats {
            session_id,
            rtt_us,
            jitter_us,
            packet_loss_rate,
            nack_sent_count,
            ..
        } = *message
        else {
            return None;
        };
        if !(0.0..=1.0).contains(&packet_loss_rate) {
            return None;
        }
        match self.last {
            Some((sid, last)) if sid == session_id && sequence <= last => return None,
            Some((sid, _)) if sid == session_id => {}
            _ => self.shadow = None,
        }
        self.last = Some((session_id, sequence));
        Some(DeliveryReport {
            rtt_us,
            jitter_us,
            loss: packet_loss_rate,
            repaired: nack_sent_count,
            sent: 0,
        })
    }

    pub(super) fn update(
        &mut self,
        cc: &mut CongestionController,
        report: DeliveryReport,
        now: Instant,
    ) -> (DelaySignal, Option<u32>) {
        let shadow_rate = if self.mode == Mode::Shadow {
            let shadow = self.shadow.get_or_insert_with(|| cc.clone());
            let estimate = shadow.update_report_at(report, now, true);
            tracing::debug!(
                ?estimate,
                queue_us = report
                    .rtt_us
                    .saturating_sub(shadow.min_rtt_us().unwrap_or_default()),
                "ABR shadow"
            );
            Some(shadow.current_bitrate_kbps())
        } else {
            None
        };
        let signal = cc.update_report_at(report, now, self.mode == Mode::Trend);
        (signal, shadow_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(repaired: u32) -> ControlMessage {
        ControlMessage::ClientStats {
            session_id: 7,
            rtt_us: 5_000,
            jitter_us: 500,
            decode_latency_us: 50,
            render_latency_us: 70,
            packet_loss_rate: 0.,
            nack_sent_count: repaired,
        }
    }

    #[test]
    fn v2_stats_use_repaired_fragments_and_ignore_late_reports() {
        let mut feedback = Feedback::new(Mode::Legacy);
        let wire = stats(100).to_packet().unwrap();
        let mut report = feedback
            .accept(&ControlMessage::from_packet(&wire).unwrap(), 10)
            .unwrap();
        assert_eq!(report.repaired, 100);
        report.sent = 1000;
        let mut cc = CongestionController::new(Default::default());
        feedback.update(&mut cc, report, Instant::now());
        assert_eq!(cc.current_bitrate_kbps(), 23_750);
        for sequence in [9, 10] {
            assert!(feedback.accept(&stats(0), sequence).is_none());
        }
        feedback.settings(7, 14);
        assert!(feedback.accept(&stats(0), 13).is_none());
        feedback.settings(8, 20);
        assert!(feedback.accept(&stats(0), 1).is_some());
    }

    #[test]
    fn shadow_only_predicts_and_upgrades_require_clean_recent_feedback_in_trend_mode() {
        let host = RemoteWardHost::new(HostConfig::default());
        let state = host.state();
        *state.stream_size.write() = StreamSize::P720;
        let now = Instant::now();
        for mode in [Mode::Shadow, Mode::Legacy, Mode::Trend] {
            let mut feedback = Feedback::new(mode);
            let mut cc = CongestionController::new(Default::default());
            cc.set_bitrate_ceiling(25_000);
            let mut report = feedback.accept(&stats(0), 1).unwrap();
            report.sent = 2500;
            let mut predicted = None;
            for (i, rtt) in [5_000, 9_000, 13_000].into_iter().enumerate() {
                report.rtt_us = rtt;
                (_, predicted) =
                    feedback.update(&mut cc, report, now + Duration::from_secs(i as u64));
            }
            assert_eq!(
                cc.current_bitrate_kbps(),
                if mode == Mode::Trend { 24_375 } else { 25_000 }
            );
            assert_eq!(predicted, (mode == Mode::Shadow).then_some(24_375));
            *state.congestion.write() = cc;
            assert!(mode.allow_size(&state, StreamSize::P540));
            assert_eq!(
                mode.allow_size(&state, StreamSize::Native),
                mode != Mode::Trend
            );
        }
    }
}
