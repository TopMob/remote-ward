"""Find suspect intervals in Remote-Ward S1 telemetry without loading a session into memory."""

import argparse
from collections import Counter, deque
import json
from pathlib import Path


CUMULATIVE = ("plc", "underruns", "audio_drops", "audio_decode_errors", "audio_resets",
              "output_errors", "output_restarts")
CLIENT = ("unreachable", "refreshing", "missing", "socket_errors", "invalid_media",
          "sequence_gaps", "waiting_idr")
HOST = ("queue_overflows", "video_send_errors", "audio_send_errors", "encode_errors")
CONTEXT = {
    "client": ("last_assembled_id", "assembled", "decoded", "presented", "video_kbps",
               "presented_gap_max_us", "arrival_excess_max_us", "raw_max_us", "decoded_max_us",
               "audio_packets", "audio_age_ms", "audio_gap_ms", "audio_queue_min_ms",
               "audio_queue_max_ms", "playback_gap_max_us", "audio_enabled", "audio_ready",
               "audio_confirmed", "pong_age_ms", "jitter_us", "feedback_rtt_us", "repaired",
               "view_interrupted", "video_present_busy", "evicted"),
    "host": ("last_sent_id", "target_fps", "capture_limit_fps", "target_kbps", "captured",
             "encoded", "keyframes", "encoder_busy", "encode_max_us", "queue_discards",
             "queue_max_us", "send_max_us", "video_sent", "audio_enabled", "audio_chunks",
             "audio_sent", "audio_send_gap_max_us"),
}


def detect(row, previous, role, threshold_us):
    client = role == "client"
    flags = {k: row[k] for k in (CLIENT if client else HOST) if row[k]}
    if previous:
        elapsed = (row["end_ms"] - previous["end_ms"]) * 1000
        if abs(elapsed - row["interval_us"]) > 100_000:
            flags["timeline_gap_us"] = elapsed - row["interval_us"]
    if row["interval_us"] >= 1_500_000:
        flags["long_window_us"] = row["interval_us"]
    if client:
        for key in CUMULATIVE:
            delta = row[key] - previous.get(key, 0)
            if delta < 0:
                raise ValueError(f"Счётчик {key} уменьшился. Проверьте границы сеанса")
            if delta:
                flags[key] = delta
        if row["audio_enabled"]:
            if not row["audio_ready"]:
                flags["output_unavailable"] = 1
            if row["audio_packets"] and (row["playback_gap_max_us"] or 0) >= threshold_us:
                flags["playback_gap_us"] = row["playback_gap_max_us"]
            if previous.get("audio_enabled"):
                if row["audio_gap_ms"] * 1000 >= threshold_us:
                    flags["audio_arrival_gap_ms"] = row["audio_gap_ms"]
                if not row["audio_packets"] and previous["audio_packets"]:
                    flags["audio_packets_stopped"] = 1
        if not row["view_interrupted"]:
            if row["video_kbps"] and not row["presented"]:
                flags["video_without_present"] = 1
            for key in ("arrival_excess_max_us", "raw_max_us", "decoded_max_us"):
                if (row[key] or 0) >= threshold_us:
                    flags[key] = row[key]
            if ((row["presented_gap_max_us"] or 0) >= threshold_us
                    and row["assembled"] >= 2 and row["assembled_gap_max_us"] is not None
                    and row["presented_gap_max_us"] - row["assembled_gap_max_us"] >= threshold_us
                    and previous and not previous["view_interrupted"]):
                flags["presentation_gap_us"] = row["presented_gap_max_us"]
    else:
        for key in ("queue_max_us", "encode_max_us", "send_max_us", "audio_send_gap_max_us"):
            if (row[key] or 0) >= threshold_us:
                flags[key] = row[key]
        if (row["audio_enabled"] and previous.get("audio_enabled")
                and previous["audio_sent"] and not row["audio_sent"]):
            flags["audio_send_stopped"] = 1
    return flags


def analyze(lines, threshold_ms=50, context=2):
    previous = {}
    pending = deque(maxlen=context)
    remaining = 0
    counts = Counter()
    enabled = active = total = affected = 0
    role = None
    for number, line in enumerate(lines, 1):
        try:
            row = json.loads(line)
            if role is None:
                role = "client" if "presented" in row else "host"
            packet_key = "audio_packets" if role == "client" else "audio_sent"
            keys = ("end_ms", "interval_us") + CONTEXT[role]
            snapshot = {k: row[k] for k in keys}
            if row["interval_us"] <= 0 or any(
                    v is not None and (not isinstance(v, int) or v < 0) for v in snapshot.values()):
                raise ValueError("Некорректные данные замера")
            flags = detect(row, previous, role, threshold_ms * 1000)
            if any(type(value) is not int for value in flags.values()):
                raise ValueError("Некорректный счётчик")
        except (ValueError, KeyError, TypeError) as error:
            raise ValueError(f"Строка {number}, нужен журнал S1 одного сеанса ({error})") from error
        previous = row
        total += row["interval_us"]
        enabled += int(bool(row["audio_enabled"]))
        active += int(row[packet_key] > 0)
        snapshot.update(line=number, flags=flags)
        if flags:
            counts.update(flags.keys())
            affected += 1
            yield from pending
            pending.clear()
            yield snapshot
            remaining = context
        elif remaining:
            yield snapshot
            remaining -= 1
        else:
            pending.append(snapshot)
    if not previous:
        yield dict(windows=0, warning="no_complete_windows")
        return
    yield dict(role=role, windows=number, seconds=round(total / 1e6, 2),
               audio_enabled_windows=enabled, audio_packet_windows=active,
               flagged_windows=affected, windows_by_flag=dict(counts),
               warning="no_audio_packets" if enabled and not active else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", nargs="+", type=Path)
    parser.add_argument("--threshold-ms", type=int, default=50)
    parser.add_argument("--context", type=int, default=2)
    parser.add_argument("--summary", action="store_true")
    args = parser.parse_args()
    if args.threshold_ms < 1 or not 0 <= args.context <= 60:
        parser.error("Порог должен быть положительным, контекст от 0 до 60 окон")
    for index, path in enumerate(args.logs, 1):
        try:
            with path.open(encoding="utf-8-sig") as file:
                for record in analyze(file, args.threshold_ms, args.context):
                    if not args.summary or "windows" in record:
                        print(json.dumps(dict(log=index, **record), ensure_ascii=False))
        except (OSError, ValueError) as error:
            parser.error(f"Журнал {index}, {error}")


if __name__ == "__main__":
    main()
