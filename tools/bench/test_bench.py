import json
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path

from bench import template
from metrics import REPAIRS, client_metrics, resources, samples
from report import ENVIRONMENT, compare, order, validate_config, validate_result


class BenchTests(unittest.TestCase):
    def setUp(self):
        self.config = template(60)
        for key in ENVIRONMENT:
            self.config[key] = "test"
        for side in "ab":
            self.config[side] = dict(product="test", version=side, sync="off",
                                     codec="HEVC", target_kbps=3000)
        summary = dict(decoded_frames=2640, unique_frames=2640, delivered_fps=60,
                       interval_p50_ms=16, interval_p95_ms=17, interval_p99_ms=18,
                       freeze_count=0, freeze_total_ms=0)
        video = dict(whole=summary, motion=summary.copy(), seconds=44, frames=2640,
                     skipped_ids=0, clarity={"mode": "temporal_convergence", "samples": {}})
        self.runs = [dict(config=deepcopy(self.config), name=name, video=deepcopy(video),
                          start_ms=60000 * (i + 1), reference=None, sha256=str(i), kbps=3000,
                          rtt_ms=5, codec="HEVC", input_ms=None, sizes=["1920x1080"])
                     for i, name in enumerate(order(3))]

    def test_paired_median_and_warning(self):
        self.assertEqual(order(3), ["local", "a1", "b1", "b2", "a2", "a3", "b3"])
        for run, delta in zip(self.runs[1:], [0, 3, 5, 1, 2, 4]):
            run["video"]["motion"]["interval_p99_ms"] += delta
        report = compare(self.config, self.runs)
        self.assertIn("3.00 [2.00 … 4.00]", report)
        self.assertIn("регрессию interval_p99_ms", report)
        self.assertIn("стабилизацию", report)

    def test_invalid_pair(self):
        for key, value in (("start_ms", 5), ("sha256", "0"), ("kbps", float("nan")),
                           ("codec", "H264"), ("reference", "other")):
            runs = deepcopy(self.runs)
            runs[2][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                compare(self.config, runs)
        self.runs[1]["config"]["client_hz"] = 120
        with self.assertRaises(ValueError):
            compare(self.config, self.runs)

    def test_calibration(self):
        for key, value in (("skipped_ids", 1), ("frames", 1200), ("seconds", 10), ("seconds", 45)):
            local = deepcopy(self.runs[0])
            local["video"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                validate_result(local, "local", self.config)
        self.runs[0]["video"]["motion"]["interval_p95_ms"] = 23
        with self.assertRaises(ValueError):
            compare(self.config, self.runs)

    def test_settings(self):
        for key, value in (("fps", 120), ("pairs", 2), ("warmup", 9),
                           ("profile", "step"), ("client_gpu", "")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                validate_config({**self.config, key: value})

    def test_client_timeline_rejects_missing_second_and_overlaps(self):
        rows = [dict(end_ms=i * 1000, interval_us=1_000_000) for i in range(1, 45)]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "samples.jsonl"

            def read(data):
                path.write_text("\n".join(map(json.dumps, data)))
                return samples(path, 0, 44000)[0]

            self.assertEqual(len(read(rows)), 44)
            for index in (0, 21, 43):
                with self.subTest(index=index), self.assertRaises(ValueError):
                    read(rows[:index] + rows[index + 1:])
            for interval in (0, -1, 500_000, 1_800_000):
                with self.subTest(interval=interval), self.assertRaises(ValueError):
                    read(rows[:21] + [dict(rows[21], interval_us=interval)] + rows[22:])
            rows[21].update(end_ms=22201, interval_us=1_200_000)
            rows[22].update(interval_us=800_000)
            self.assertEqual(len(read(rows)), 44)

    def test_metrics_and_cumulative_audio(self):
        row = dict(interval_us=1000000, rtt_us=30000, startup_us=50000, codec="H264",
                   raw_max_us=300, decoded_max_us=None, width=1920, height=1080,
                   expected=100, missing=1, repaired=2, decoded=60, assembled=61,
                   presented=58, evicted=1, video_kbps=4000, audio_kbps=160,
                   audio_gap_ms=17, audio_drops=0, cpu_pct=5, working_set_mib=42,
                   gpu_peak_engine_pct=None)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "samples.jsonl"
            path.write_text("".join(json.dumps(dict(**row, end_ms=i * 1000, plc=i * 2,
                                                     underruns=i)) + "\n" for i in range(10)))
            data = client_metrics(path, 2100, 6500)
            self.assertEqual(data["windows"], 3)
            self.assertEqual(data["covered_ms"], 3000)
            self.assertEqual(client_metrics(path, 2000, 6000)["plc"], 8)
            self.assertEqual(data["plc"], 6)
            self.assertEqual(data["rtt_ms"], 30)
            self.assertEqual(data["lost_before"], 9)
            self.assertEqual(data["presented"], 174)
            self.assertNotIn("repaired_inputs", data)
            self.assertIsNone(data["max_window_input_p95_us"])
            rows = [json.loads(line) for line in path.read_text().splitlines()]
            rows[2]["end_ms"] = 1999
            path.write_text("\n".join(map(json.dumps, rows)))
            self.assertEqual(client_metrics(path, 2000, 6000)["plc"], 8)
            for sample in rows:
                sample.update(dict.fromkeys(REPAIRS, 2))
                sample.update(audio_p99_us=10000, input_p95_us=sample["end_ms"] // 100)
            path.write_text("\n".join(map(json.dumps, rows)))
            self.assertEqual(client_metrics(path, 2100, 6500)["repaired_inputs"], 6)
            self.assertEqual(client_metrics(path, 2100, 6500)["max_window_input_p95_us"], 60)
            for sample in rows:
                sample.update(nack_sent=1, nack_indices_sent=4)
            path.write_text("\n".join(map(json.dumps, rows)))
            data = client_metrics(path, 2100, 6500)
            self.assertEqual((data["nack_sent"], data["nack_indices_sent"], data["repaired"]), (3, 12, 6))
            del rows[4]["nack_sent"]
            path.write_text("\n".join(map(json.dumps, rows)))
            with self.assertRaises(ValueError):
                client_metrics(path, 2100, 6500)
            rows[4]["nack_sent"] = 1
            del rows[4]["repair_requests"]
            path.write_text("\n".join(map(json.dumps, rows)))
            with self.assertRaises(ValueError):
                client_metrics(path, 2100, 6500)
            self.assertIsNone(data["decoded_max_us"])
            self.assertIsNone(resources(path)["gpu_peak_engine_pct"])
            with self.assertRaises(ValueError):
                client_metrics(path, 2000, 20000)


if __name__ == "__main__":
    unittest.main()
