import json
import math
from statistics import mean, median

from video import require

REPAIRS = ("repair_requests", "repair_unique", "repair_retries", "repair_skipped", "repair_late",
           "repair_assembled", "repaired_inputs")


def number(value, lower=0):
    return type(value) in (float, int) and math.isfinite(value) and value >= lower


def samples(path, start, end):
    rows = []
    with path.open(encoding="utf-8-sig") as file:
        for line in file:
            item = json.loads(line)
            if start <= item["end_ms"] <= end:
                rows.append(item)
    require(len(rows) >= 2 and rows[0]["end_ms"] <= start + 2200
            and rows[-1]["end_ms"] >= end - 2200, "Нет данных на весь интервал записи")
    require(all(0 < b["end_ms"] - a["end_ms"] < 2500 for a, b in zip(rows, rows[1:])),
            "Пропуски или неверный порядок замеров")
    return rows


def client_metrics(path, start, end):
    rows = samples(path, start, end)
    windows = [s for s in rows if s["end_ms"] - s["interval_us"] / 1000 >= start]
    require(windows and all(s["codec"] in ("H264", "HEVC") for s in windows),
            "Нет согласованного формата")
    result = {"windows": len(windows), "startup_us": windows[-1]["startup_us"]}
    for key in ("assembled", "decoded", "evicted", "presented", "expected", "missing", "repaired"):
        result[key] = sum(s[key] for s in windows)
    if any(key in s for s in windows for key in REPAIRS):
        require(all(type(s.get(key)) is int and s[key] >= 0 for s in windows for key in REPAIRS),
                "Неполные или неверные счётчики восстановления")
        for key in REPAIRS:
            result[key] = sum(s[key] for s in windows)
    for key in ("plc", "audio_drops", "underruns"):
        result[key] = rows[-1][key] - rows[0][key]
    for key in ("raw_max_us", "decoded_max_us", "audio_gap_ms"):
        result[key] = max((s[key] for s in windows if s[key] is not None), default=None)
    for key in ("audio_p99_us", "input_p95_us"):
        values = [s[key] for s in windows if s.get(key) is not None]
        require(all(number(value) for value in values), "Неверная задержка " + key)
        result["max_window_" + key] = max(values, default=None)
    rtt = [s["rtt_us"] for s in windows if s["rtt_us"] is not None]
    result["rtt_ms"] = median(rtt) / 1000 if rtt else None
    result["video_kbps"] = round(mean(s["video_kbps"] for s in windows))
    result["audio_kbps"] = round(mean(s["audio_kbps"] for s in windows))
    result["lost_before"] = result["missing"] + result["repaired"]
    require(all(v is None or number(v) for v in result.values()), "Некорректные счётчики клиента")
    for s in windows:
        require(all(type(s[key]) is int and s[key] > 0 for key in ("width", "height")),
                "Некорректные размеры кадра")
    result["formats"] = sorted({f'{s["codec"]} {s["width"]}x{s["height"]}' for s in windows})
    return result


def resources(path):
    with path.open(encoding="utf-8-sig") as file:
        rows = [json.loads(line) for line in file]
    require(len(rows) >= 2, "Недостаточно замеров нагрузки")
    result = {}
    for key in ("cpu_pct", "gpu_peak_engine_pct", "working_set_mib"):
        values = [s[key] for s in rows if s[key] is not None]
        require(all(number(v) for v in values), "Неверные данные загрузки")
        result[key] = round(mean(values), 2) if values else None
    return result
