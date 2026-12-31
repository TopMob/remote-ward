import json
import unittest

from incidents import analyze, CLIENT, CONTEXT, CUMULATIVE, HOST


def sample(index, role="client", **changes):
    counters = CLIENT + CUMULATIVE if role == "client" else HOST
    row = dict.fromkeys(CONTEXT[role] + counters, 0)
    row.update(end_ms=index * 1000, interval_us=1_000_000)
    if role == "client":
        row.update(assembled_gap_max_us=0, audio_ready=1)
    row.update(changes)
    return json.dumps(row)


class IncidentTests(unittest.TestCase):
    def test_overlapping_context_and_cumulative_counters(self):
        rows = [sample(i, underruns=int(i >= 3), plc=2 * int(i >= 5)) for i in range(1, 9)]
        *events, summary = analyze(rows, context=1)
        self.assertEqual([e["line"] for e in events], [2, 3, 4, 5, 6])
        self.assertEqual(events[3]["flags"], {"plc": 2})
        self.assertEqual(summary["windows_by_flag"], {"underruns": 1, "plc": 1})

    def test_no_audio_and_empty_session_are_explicit(self):
        self.assertEqual(list(analyze([])), [{"warning": "no_complete_windows", "windows": 0}])
        summary, = analyze([sample(1, audio_enabled=1)])
        self.assertEqual(summary["warning"], "no_audio_packets")

    def test_paused_then_resumed_audio(self):
        rows = [sample(1, audio_enabled=1, audio_packets=50), sample(2, audio_enabled=1),
                sample(3, audio_enabled=1, audio_packets=20, audio_gap_ms=1100,
                       playback_gap_max_us=51_000), sample(4)]
        stop, resume, summary = analyze(rows, context=0)
        self.assertEqual(stop["flags"], {"audio_packets_stopped": 1})
        self.assertEqual(resume["flags"], {"audio_arrival_gap_ms": 1100, "playback_gap_us": 51000})
        self.assertEqual(summary["audio_packet_windows"], 2)

    def test_static_desktop_and_hidden_window(self):
        rows = [sample(1), sample(2, assembled=5, presented_gap_max_us=3_000_000,
                                  assembled_gap_max_us=3_000_000),
                sample(3, view_interrupted=1, video_kbps=1000),
                sample(4, video_kbps=1000, unreachable=1, missing=42)]
        event, summary = analyze(rows, context=0)
        self.assertEqual(event["flags"], {"unreachable": 1, "missing": 42, "video_without_present": 1})
        self.assertEqual(summary["flagged_windows"], 1)

    def test_host_keyframe_replacement_and_overflow_are_distinct(self):
        rows = [sample(1, "host", queue_discards=2, keyframes=1),
                sample(2, "host", queue_overflows=1, queue_max_us=32_000)]
        event, summary = analyze(rows, threshold_ms=30, context=0)
        self.assertEqual(event["flags"], {"queue_overflows": 1, "queue_max_us": 32000})
        self.assertEqual(summary["role"], "host")

    def test_corrupt_mixed_or_restarted_log_is_rejected(self):
        for line in ("{", "{}", sample(2, "host"), sample(2, plc=0)):
            with self.assertRaisesRegex(ValueError, "Строка 2"):
                list(analyze([sample(1, plc=1), line]))
