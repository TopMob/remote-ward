import functools
import http.server
import math
from pathlib import Path
import subprocess
import sys

REVISION = "b6200eeb2aa10ffc5d8b37a529b6a8e7a0971fdd"
UPSTREAM = Path(__file__).resolve().parents[2] / "target" / "rd-bench"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def setup():
    if not UPSTREAM.exists():
        subprocess.run(["git", "clone", "--no-checkout",
                        "https://github.com/LewisOrton/remote-desktop-benchmark.git",
                        str(UPSTREAM)], check=True)
        subprocess.run(["git", "checkout", "--detach", REVISION], cwd=UPSTREAM, check=True)
    check_install()


def check_install():
    require(UPSTREAM.is_dir(), "Сначала выполните setup")
    for args, expected in [(["rev-parse", "HEAD"], REVISION), (["status", "--porcelain"], "")]:
        actual = subprocess.check_output(["git", *args], cwd=UPSTREAM, text=True)
        require(actual.strip() == expected, "Нужна чистая копия rd-bench " + REVISION)
    for name in ("ffmpeg", "ffprobe"):
        subprocess.run([name, "-version"], check=True, stdout=subprocess.DEVNULL)
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(UPSTREAM))


def serve(fps):
    check_install()
    handler = functools.partial(http.server.SimpleHTTPRequestHandler,
                                directory=str(UPSTREAM / "workload"))
    with http.server.ThreadingHTTPServer(("127.0.0.1", 8787), handler) as server:
        print(f"http://127.0.0.1:8787/?fps={fps}&ui=0", flush=True)
        server.serve_forever()


def moving_segments(video, timing, width, height):
    from rd_bench.analyzer import DecodedSample
    from rd_bench.barcode import decode_frame

    strip = max(8, height // 12)
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-i", str(video), "-map", "0:v:0",
           "-fps_mode", "passthrough", "-vf", f"crop={width}:{strip}:0:0:exact=1",
           "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]
    segments = []
    active = None
    hint = None
    previous = None
    missing = skips = 0
    modes = set()
    size = width * strip * 3
    with subprocess.Popen(cmd, stdout=subprocess.PIPE) as process:
        try:
            for pts, duration in timing:
                data = process.stdout.read(size)
                require(len(data) == size, "Поток кадров короче списка PTS")
                hit = decode_frame(data, width, strip, hint=hint)
                if hit is None:
                    missing += 1
                    continue
                hint = (hit.row_y, hit.x0, hit.x1)
                if previous is not None:
                    step = (hit.frame_id - previous) % 65536
                    require(step < 32768, "Номера кадров идут назад")
                    skips += max(0, step - 1)
                previous = hit.frame_id
                if hit.phase_id == 1 and hit.mode_id == 0:
                    active = None
                    continue
                require(hit.phase_id == 0, "Неизвестная фаза сцены")
                modes.add(hit.mode_id)
                if active is None:
                    active = []
                    segments.append(active)
                active.append(DecodedSample(pts, duration, hit))
            require(not process.stdout.read(1), "Поток кадров длиннее списка PTS")
            require(process.wait() == 0, "Ошибка чтения кадров")
        finally:
            if process.poll() is None:
                process.kill()
    require(modes == {0, 1, 2, 3}, "Нужен полный цикл из четырёх движущихся сцен")
    return segments, missing, skips


def analyze(video, reference, config, calibration):
    from rd_bench import analyzer

    fps = config["fps"]
    meta = analyzer.probe_video(video)
    require((meta.width, meta.height) == (config["width"], config["height"]),
            "Размер записи не совпадает с тестовой областью")
    timing = analyzer.probe_decoded_frame_timing(video, meta.fps)
    require(len(timing) > 1, "Недостаточно кадров")
    duration = timing[-1][0] + timing[-1][1] - timing[0][0]
    require(math.isfinite(duration) and abs(duration - config["seconds"]) <= 1 / fps + 0.001,
            "Проверьте длительность записи относительно seconds")
    steps = [b[0] - a[0] for a, b in zip(timing, timing[1:])] + [timing[-1][1]]
    require(min(steps) > 0 and max(steps) <= 2 / fps + 0.001,
            "Разрыв временной шкалы записи, проверьте рекордер")
    require(len(timing) / duration >= 0.99 * fps, "Частота записи ниже требуемой")
    segments, missing, skips = moving_segments(video, timing, meta.width, meta.height)
    require(missing == 0, f"Нечитаемых меток: {missing}. Проверьте область и качество записи")
    motion = analyzer._summarize_segments(segments, source_fps=fps)
    if calibration:
        require(skips == 0 and motion["delivered_fps"] >= 0.98 * fps
                and motion["freeze_count"] == 0, "Локальный прогон теряет кадры")
    if reference:
        require(reference.is_file(), "Нет PNG-эталона")
        ref = analyzer.probe_video(reference)
        require((ref.width, ref.height) == (meta.width, meta.height),
                "Эталон должен совпадать по размеру")
    result = analyzer.analyze_video(video, reference_png=reference, source_fps=fps)
    require(result["overall"]["decoded_frames"] == len(timing),
            "rd-bench не подтвердил все метки")
    clarity = result["post_scroll_clarity"]
    if reference:
        require(any(s["ssim"] is not None for s in clarity["samples"].values()),
                "Не удалось измерить SSIM по эталону")
    return {"seconds": round(duration, 4), "frames": len(timing), "skipped_ids": skips,
            "motion": motion, "whole": result["overall"], "clarity": clarity}
