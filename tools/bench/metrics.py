import json
import math
from statistics import mean, median

from video import require

REPAIRS = ("repair_requests", "repair_unique", "repair_retries", "repair_skipped", "repair_late",
           "repair_assembled", "repaired_inputs")
SENT_NACKS = ("nack_sent", "nack_indices_sent")


def number(value, lower=0):
    return type(value) in (float, int) and math.isfinite(value) and value >= lower


def samples(path, start, end):
    rows = []
    previous = None
    following = None
    with path.open(encoding="utf-8-sig") as file:
        for line in file:
            item = json.loads(line)
            require(number(item["end_ms"]), "Неверная метка времени клиента")
            if item["end_ms"] < start:
                previous = item
            elif item["end_ms"] <= end:
                rows.append(item)
            elif following is None:
                following = item
    require(len(rows) >= 2, "Недостаточно замеров клиента")
    timeline = rows + ([following] if following is not None and rows[-1]["end_ms"] < end else [])
    require(all(type(s["interval_us"]) is int and 0 < s["interval_us"] < 2_500_000
                for s in timeline), "Неверная длительность окна клиента")
    tolerance_ms = 50
    require(rows[0]["end_ms"] - rows[0]["interval_us"] / 1000 <= start + tolerance_ms
            and (following is not None or end - rows[-1]["end_ms"] < 1000),
            "Нет данных на весь интервал записи")
    for a, b in zip(timeline, timeline[1:]):
        elapsed = b["end_ms"] - a["end_ms"]
        require(0 < elapsed < 2500 and abs(elapsed - b["interval_us"] / 1000) <= tolerance_ms,
                "Пропуск или пересечение окон клиента")
    if rows[0]["end_ms"] - rows[0]["interval_us"] / 1000 < start:
        return rows[1:], rows[0]
    return rows, previous


def client_metrics(path, start, end):
    windows, previous = samples(path, start, end)
    require(windows and all(s["codec"] in ("H264", "HEVC") for s in windows),
            "Нет согласованного формата")
    covered_us = sum(s["interval_us"] for s in windows)
    result = {"windows": len(windows), "covered_ms": round(covered_us / 1000, 3),
              "startup_us": windows[-1]["startup_us"]}
    for key in ("assembled", "decoded", "evicted", "presented", "expected", "missing", "repaired"):
        result[key] = sum(s[key] for s in windows)
    for fields in (REPAIRS, SENT_NACKS):
        if not any(key in s for s in windows for key in fields):
            continue
        require(all(type(s.get(key)) is int and s[key] >= 0 for s in windows for key in fields),
                "Неполные или неверные счётчики восстановления")
        for key in fields:
            result[key] = sum(s[key] for s in windows)
    for key in ("plc", "audio_drops", "underruns"):
        baseline = previous[key] if previous is not None else 0
        result[key] = windows[-1][key] - baseline
    for key in ("raw_max_us", "decoded_max_us", "audio_gap_ms"):
        result[key] = max((s[key] for s in windows if s[key] is not None), default=None)
    for key in ("audio_p99_us", "input_p95_us"):
        values = [s[key] for s in windows if s.get(key) is not None]
        require(all(number(value) for value in values), "Неверная задержка " + key)
        result["max_window_" + key] = max(values, default=None)
    rtt = [s["rtt_us"] for s in windows if s["rtt_us"] is not None]
    result["rtt_ms"] = median(rtt) / 1000 if rtt else None
    for key in ("video_kbps", "audio_kbps"):
        result[key] = round(sum(s[key] * s["interval_us"] for s in windows) / covered_us)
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
