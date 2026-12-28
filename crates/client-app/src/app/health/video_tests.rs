use super::*;

fn live(start: Instant) -> Recovery {
    let mut r = Recovery::new(start);
    r.present(0, start);
    r
}

fn sample(now: Instant) -> Progress {
    Progress {
        at: Some(now),
        generation: 7,
        ..Default::default()
    }
}

#[test]
fn idle_probe_waits_for_a_fresh_present_and_obeys_original_timeout() {
    let start = Instant::now();
    let mut r = live(start);
    let now = start + PROBE_AFTER;
    assert_eq!(
        r.poll(now, now, 7, View::Visible, sample(now)),
        Action::Snapshot
    );
    assert!(r.diagnosis().unwrap().0.contains("неподвижен"));
    assert!(!r.accepts_frame(start, 7, 7));
    assert!(r.accepts_frame(now, 7, 7));
    assert_eq!(
        r.poll(now, now, 7, View::Visible, sample(now)),
        Action::None
    );
    let later = start + VIDEO_STALLED;
    r.poll(later, later, 7, View::Visible, sample(later));
    assert_eq!(r.status(), Status::Refreshing);
    assert!(!r.accepts_frame(now, 7, 7));
    r.present(r.epoch(), start + EXPIRE_AFTER);
    assert_eq!(r.status(), Status::Expired);
}

#[test]
fn incomplete_video_allows_one_repair_then_requests_idr() {
    let start = Instant::now();
    let now = start + PROBE_AFTER;
    let mut r = live(start);
    let p = Progress {
        video: true,
        nacks: 1,
        missing: 1,
        ..sample(now)
    };
    assert_eq!(r.poll(now, now, 7, View::Visible, p), Action::WaitForRepair);
    assert_eq!(
        r.poll(now + PING_INTERVAL, now, 7, View::Visible, p),
        Action::Snapshot
    );
    assert_eq!(
        live(start).poll(
            now,
            now,
            7,
            View::Visible,
            Progress {
                waiting_idr: true,
                assembled: 1,
                ..p
            }
        ),
        Action::WaitForKeyframe
    );
    for p in [
        Progress { skipped: 1, ..p },
        Progress {
            reference_gap: true,
            assembled: 1,
            ..p
        },
    ] {
        let mut r = live(start);
        assert_eq!(r.poll(now, now, 7, View::Visible, p), Action::Snapshot);
        assert!(r.diagnosis().unwrap().1.contains("ключевой"));
    }
}

#[test]
fn decoder_reset_is_once_per_stall_and_generation_checked() {
    let start = Instant::now();
    let now = start + PROBE_AFTER;
    let mut r = live(start);
    let p = Progress {
        assembled: 3,
        inputs: 3,
        ..sample(now)
    };
    for invalid in [
        Progress { generation: 6, ..p },
        Progress {
            at: Some(start),
            ..p
        },
        Progress { presented: 1, ..p },
        Progress { at: None, ..p },
    ] {
        assert_eq!(
            live(start).poll(now, now, 7, View::Visible, invalid),
            Action::Snapshot
        );
    }
    assert_eq!(r.poll(now, now, 7, View::Visible, p), Action::ResetDecoder);
    assert!(!r.accepts_frame(now, 7, 8));
    for offset in 1..7 {
        let at = now + Duration::from_secs(offset);
        let next = Progress {
            generation: 8,
            at: Some(at),
            ..p
        };
        assert_eq!(r.poll(at, at, 8, View::Visible, next), Action::Snapshot);
    }
    assert_eq!(r.status(), Status::Refreshing);
    let at = start + EXPIRE_AFTER;
    assert_eq!(r.poll(at, at, 8, View::Visible, p), Action::None);
    assert_eq!(r.status(), Status::Expired);
    assert_eq!(
        live(start).poll(now, now, 7, View::Visible, p),
        Action::ResetDecoder
    );
}

#[test]
fn renderer_recovery_requires_visible_window_and_new_frames() {
    let start = Instant::now();
    let now = start + PROBE_AFTER;
    let p = Progress {
        decoded: 20,
        ..sample(now)
    };
    let mut r = live(start);
    r.present_failed(7);
    let view = Visibility {
        resized: Some(now),
        ..Default::default()
    };
    assert_eq!(r.poll(now, now, 7, view.view(now, false), p), Action::None);
    let later = now + Duration::from_millis(400);
    assert_eq!(
        r.poll(later, later, 7, view.view(later, false), p),
        Action::RecreateRenderer
    );
    assert!(r.diagnosis().unwrap().0.contains("Present"));
    assert_eq!(
        r.poll(later + PING_INTERVAL, later, 7, View::Visible, p),
        Action::Snapshot
    );
    assert!(!r.accepts_frame(now, 7, 8));
    let at = start + VIDEO_STALLED;
    r.poll(at, at, 8, View::Visible, sample(at));
    assert_eq!(r.status(), Status::Refreshing);
    assert!(r.accepts_frame(at, 8, 8));
    r.present(r.epoch(), at);
    assert_eq!(r.status(), Status::Live);
    assert!(r.diagnosis().unwrap().0.contains("Present"));
    let at = at + PROBE_AFTER;
    assert_eq!(
        r.poll(
            at,
            at,
            8,
            View::Visible,
            Progress {
                decoded: 1,
                generation: 8,
                ..sample(at)
            }
        ),
        Action::RecreateRenderer
    );
    assert!(!r.diagnosis().unwrap().0.contains("Present"));
}

#[test]
fn clipboard_lifetime_survives_minimize_but_not_link_loss() {
    let start = Instant::now();
    let mut r = Recovery::new(start);
    let live = r.live_signal();
    assert!(!live.load(Ordering::Acquire));
    r.present(0, start);
    for i in 1..=30 {
        let now = start + Duration::from_secs(i);
        r.poll(now, now, 7, View::Hidden, sample(now));
        assert!(live.load(Ordering::Acquire));
        assert!(!r.accepts_frame(now, 7, 7));
    }
    let last = start + Duration::from_secs(30);
    r.poll(last + SUSPECT_AFTER, last, 7, View::Hidden, sample(last));
    assert!(!live.load(Ordering::Acquire));
}

#[test]
fn hidden_display_pauses_video_but_not_heartbeat() {
    let t = Instant::now();
    for (minimized, occluded, dxgi_occluded) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut r = live(t);
        let hidden = Visibility {
            occluded,
            dxgi_occluded,
            resized: None,
        }
        .view(t, minimized);
        for i in 1..30 {
            let now = t + Duration::from_secs(i);
            assert_eq!(
                r.poll(
                    now,
                    now,
                    7,
                    hidden,
                    Progress {
                        decoded: 10,
                        ..sample(now)
                    }
                ),
                Action::None
            );
            assert!(!r.accepts_frame(now, 7, 7));
        }
        let now = t + Duration::from_secs(30);
        assert_eq!(
            r.poll(now, now, 7, View::Visible, sample(now)),
            Action::Snapshot
        );
        assert!(!r.accepts_frame(now - PING_INTERVAL, 7, 7));
        assert_eq!(r.status(), Status::Live);
        r.poll(now + PING_INTERVAL, now, 7, hidden, sample(now));
        assert_eq!(
            r.poll(now + SUSPECT_AFTER, now, 7, hidden, sample(now)),
            Action::None
        );
        assert_eq!(r.status(), Status::Unreachable);
        r.poll(now + EXPIRE_AFTER, now, 7, hidden, sample(now));
        assert_eq!(r.status(), Status::Expired);
    }
}

#[test]
fn gpu_loss_and_late_visible_frames_do_not_restart_the_stall_deadline() {
    let start = Instant::now();
    let mut r = live(start);
    r.device_lost(start + PING_INTERVAL);
    assert!(!r.accepts_frame(start, 7, 7));
    let now = start + PROBE_AFTER;
    let p = Progress {
        decoded: 2,
        ..sample(now)
    };
    assert_eq!(r.poll(now, now, 7, View::Visible, p), Action::Snapshot);
    assert!(r.diagnosis().unwrap().0.contains("D3D11"));
    let end = start + EXPIRE_AFTER;
    r.poll(end, end, 7, View::Visible, p);
    assert_eq!(r.status(), Status::Expired);
}

#[test]
fn host_silence_preempts_local_recovery_even_with_decoder_output() {
    let t = Instant::now();
    let mut r = live(t);
    let at = t + PROBE_AFTER;
    let p = Progress {
        decoded: 2,
        ..sample(at)
    };
    assert_eq!(r.poll(at, t, 7, View::Visible, p), Action::None);
    assert_eq!(r.status(), Status::Unreachable);
    assert!(!r.accepts_frame(at, 7, 7));
    let back = at + PING_INTERVAL;
    assert_eq!(r.poll(back, back, 7, View::Visible, p), Action::Snapshot);
    assert_eq!(r.status(), Status::Refreshing);
    assert!(!r.accepts_frame(back, 7, 8));
    assert!(r.accepts_frame(back, 8, 8));
    r.present(r.epoch(), back);
    assert_eq!(r.status(), Status::Live);
}
