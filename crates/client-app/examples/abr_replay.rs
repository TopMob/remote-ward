use anyhow::{ensure, Context, Result};
use core_transport::congestion::{CongestionConfig, CongestionController, DeliveryReport};
use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct Window {
    interval_us: u64,
    feedback_rtt_us: u32,
    jitter_us: u32,
    missing: u64,
    expected: u64,
    repaired: u64,
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .context("usage: abr_replay <client.jsonl> <ceiling_kbps>")?;
    let ceiling = args
        .next()
        .and_then(|v| v.to_str()?.parse::<u32>().ok())
        .context("missing ceiling in kbps")?;
    ensure!(
        (core_protocol::MIN_VIDEO_KBPS..=core_protocol::MAX_VIDEO_KBPS).contains(&ceiling),
        "invalid ceiling"
    );
    let mut legacy = CongestionController::new(CongestionConfig {
        initial_bitrate_kbps: ceiling,
        max_bitrate_kbps: ceiling,
        ..Default::default()
    });
    let mut trend = legacy.clone();
    let mut now = Instant::now();
    let mut windows = 0;
    println!("window,rtt_us,jitter_us,expected,missing,repaired,legacy_kbps,trend_kbps,signal");
    for line in BufReader::new(std::fs::File::open(path)?).lines() {
        let w: Window = serde_json::from_str(&line?).with_context(|| {
            format!(
                "invalid window {} (stage 6 recording required)",
                windows + 1
            )
        })?;
        ensure!(
            w.interval_us > 0 && w.missing <= w.expected,
            "invalid counters at window {}",
            windows + 1
        );
        now = now
            .checked_add(Duration::from_micros(w.interval_us))
            .context("interval overflow")?;
        let report = DeliveryReport {
            rtt_us: w.feedback_rtt_us,
            jitter_us: w.jitter_us,
            sent: w.expected.try_into()?,
            repaired: w.repaired.try_into()?,
            loss: if w.expected >= 50 {
                w.missing as f32 / w.expected as f32
            } else {
                0.
            },
        };
        legacy.update_report_at(report, now, false);
        let signal = trend.update_report_at(report, now, true);
        windows += 1;
        println!(
            "{windows},{},{},{},{},{},{},{},{signal:?}",
            report.rtt_us,
            report.jitter_us,
            w.expected,
            w.missing,
            w.repaired,
            legacy.current_bitrate_kbps(),
            trend.current_bitrate_kbps()
        );
    }
    ensure!(windows > 0, "empty recording");
    Ok(())
}
