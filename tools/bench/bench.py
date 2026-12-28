import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time

from metrics import client_metrics, resources
from report import ENVIRONMENT, VARIANT, compare, order, validate_config, validate_result
from video import REVISION, analyze, check_install, require, serve, setup


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, data):
    with path.open("x", encoding="utf-8") as file:
        json.dump(data, file, ensure_ascii=False, indent=2, allow_nan=False)
        file.write("\n")


def digest(path):
    output = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            output.update(chunk)
    return output.hexdigest()


def template(fps):
    return dict(schema=1, rd_bench=REVISION, synthetic=False, pairs=3, fps=fps, warmup=10,
                seconds=44, width=1920, height=1080, profile="lan", direction="none",
                seed=42, rtt_ms=0, loss_pct=0, host_hz=fps, client_hz=fps,
                host_dpi=100, client_dpi=100, **dict.fromkeys(ENVIRONMENT),
                a=dict.fromkeys(VARIANT), b=dict.fromkeys(VARIANT))


def capture(path, c, x, y):
    require(not path.exists(), "Запись уже существует")
    print(f'Через {c["warmup"]} с начнётся запись {c["width"]}x{c["height"]} ({x}, {y})',
          flush=True)
    time.sleep(c["warmup"])
    start = time.time_ns() // 1_000_000
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-n", "-f", "gdigrab",
                    "-framerate", str(c["fps"]), "-draw_mouse", "0",
                    "-offset_x", str(x), "-offset_y", str(y),
                    "-video_size", f'{c["width"]}x{c["height"]}', "-i", "desktop",
                    "-t", str(c["seconds"]), "-an", "-fps_mode", "passthrough",
                    "-c:v", "libx264rgb", "-preset", "ultrafast", "-crf", "0", str(path)],
                   check=True)
    write(path.with_suffix(".capture.json"), {"start_ms": start, "config": c})


def measure(folder, c, args):
    path = (args.video or folder / (args.name + ".mkv")).resolve()
    if args.video:
        require(args.start_ms is not None, "Для внешней записи нужен --start-ms")
        start = args.start_ms
    else:
        info = read(path.with_suffix(".capture.json"))
        require(info["config"] == c, "Параметры изменились после записи")
        start = info["start_ms"]
    require(start > 0, "Некорректное время старта")
    local = args.name == "local"
    reference = args.reference.resolve() if args.reference else None
    data = {"config": c, "name": args.name, "start_ms": start, "sha256": digest(path),
            "reference": digest(reference) if reference else None}
    if not local:
        data.update(kbps=args.kbps, rtt_ms=args.rtt_ms, codec=args.codec, input_ms=args.input_ms)
        if args.client:
            s = client_metrics(args.client, start, start + 1000 * c["seconds"])
            require(len({f.split()[0] for f in s["formats"]}) == 1, "Кодек изменился за время записи")
            data["sizes"] = [f.split()[1] for f in s["formats"]]
            data.update(client=s, kbps=s["video_kbps"], rtt_ms=s["rtt_ms"],
                        codec=s["formats"][0].split()[0])
        else:
            data["sizes"] = args.stream_size
        for role in ("host_load", "viewer_load"):
            if file := getattr(args, role):
                data[role] = resources(file)
    check_install()
    data["video"] = analyze(path, reference, c, local)
    validate_result(data, args.name, c)
    write(folder / (args.name + ".json"), data)
    print(data["video"]["motion"])


def main():
    parser = argparse.ArgumentParser(description="Стенд Remote-Ward")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("setup")
    for name in ("serve", "init", "capture", "analyze", "report"):
        p = commands.add_parser(name)
        if name != "serve":
            p.add_argument("folder", type=Path)
        if name in ("serve", "init"):
            p.add_argument("--fps", type=int, choices=(60, 120, 144), default=60)
        if name in ("capture", "analyze"):
            p.add_argument("name")
        if name == "capture":
            p.add_argument("--x", type=int, required=True)
            p.add_argument("--y", type=int, required=True)
        if name == "analyze":
            for key in ("video", "reference", "client", "host-load", "viewer-load"):
                p.add_argument("--" + key, type=Path)
            p.add_argument("--start-ms", type=int)
            p.add_argument("--kbps", type=int)
            p.add_argument("--rtt-ms", type=float)
            p.add_argument("--codec", choices=("H264", "HEVC"))
            p.add_argument("--stream-size", action="append")
            p.add_argument("--input-ms", type=float)
    args = parser.parse_args()
    if args.command == "setup":
        return setup()
    if args.command == "serve":
        return serve(args.fps)
    folder = args.folder
    if args.command == "init":
        folder.mkdir(parents=True, exist_ok=True)
        write(folder / "study.json", template(args.fps))
        return
    c = read(folder / "study.json")
    validate_config(c)
    plan = order(c["pairs"])
    if args.command == "report":
        runs = [read(folder / f"{name}.json") for name in plan]
        text = compare(c, runs)
        (folder / "report.md").write_text(text, encoding="utf-8")
        print(text)
        return
    required = next((name for name in plan if not (folder / f"{name}.json").exists()), None)
    require(args.name == required, f"Следующий прогон: {required}")
    if args.name != "local":
        validate_result(read(folder / "local.json"), "local", c)
    if args.command == "capture":
        capture(folder / (args.name + ".mkv"), c, args.x, args.y)
    else:
        measure(folder, c, args)


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    try:
        main()
    except (OSError, KeyError, ValueError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"Ошибка стенда: {error}")
