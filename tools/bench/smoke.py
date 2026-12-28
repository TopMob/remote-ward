import argparse
from pathlib import Path
import subprocess
import sys

from bench import read, template, write
from report import ENVIRONMENT, order
from video import check_install, require


def generate(path, fps, run, variant):
    from rd_bench.barcode import encode_bits

    width, height = 216, 120
    cmd = ["ffmpeg", "-v", "error", "-n", "-f", "rawvideo", "-pixel_format", "gray",
           "-video_size", f"{width}x{height}", "-framerate", str(fps), "-i", "-",
           "-c:v", "ffv1", str(path)]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE) as encoder:
        with encoder.stdin:
            for i in range(31 * fps):
                index = i
                if variant == "b" and 10 * fps < i < 10 * fps + fps // 3:
                    index = 10 * fps
                second = index // fps % 22
                mode = sum(second >= edge for edge in (7, 12, 17))
                stop = int(second in (2, 3, 5, 6))
                bits = encode_bits(mode, stop, (index + run * 5000 + 65000) % 65536)
                row = b"".join(bytes([bit * 255]) * 6 for bit in bits)
                level = 128 if stop else index % 256
                encoder.stdin.write(row * 8 + bytes([level]) * (width * (height - 8)))
        encoder.wait()
        if encoder.returncode:
            raise RuntimeError("Не удалось создать видео")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("folder", type=Path)
    parser.add_argument("--fps", type=int, choices=(60, 120, 144), default=60)
    args = parser.parse_args()
    check_install()
    folder = args.folder
    folder.mkdir(parents=True)
    config = template(args.fps)
    config.update(width=216, height=120, seconds=31, synthetic=True)
    for k in ENVIRONMENT:
        config[k] = "synthetic"
    for side in "ab":
        config[side] = dict(product="fixture", version=side, sync="off", codec="H264", target_kbps=5000)
    write(folder / "study.json", config)
    cli = [sys.executable, str(Path(__file__).with_name("bench.py"))]
    reference = folder / "reference.png"
    for i, name in enumerate(order(3)):
        video = folder / f"{name}.mkv"
        generate(video, args.fps, i, name[0])
        if i == 0:
            subprocess.run(["ffmpeg", "-v", "error", "-ss", "2.5", "-i", video,
                            "-frames:v", "1", reference], check=True)
        subprocess.run([*cli, "analyze", folder, name, "--video", video, "--reference", reference,
                        "--start-ms", str(100000 + i * 60000), "--kbps", "5000",
                        "--codec", "H264", "--stream-size", "216x120", "--rtt-ms", "5"], check=True)
        data = read(folder / f"{name}.json")["video"]
        motion = data["motion"]
        paused = name.startswith("b")
        require(motion["freeze_count"] == int(paused), "Неверное число пауз")
        require(abs(motion["freeze_total_ms"] - 1000 / 3 * paused) < 1, "Неверная длина паузы")
        require(data["skipped_ids"] == (args.fps // 3 - 1) * paused, "Неверное число пропусков")
        require(motion["decoded_frames"] == args.fps * 23, "Ошибка границ движения")
        require(data["clarity"]["samples"]["500ms"]["ssim"] == 1, "Ошибка SSIM")
    subprocess.run([*cli, "report", folder], check=True)


if __name__ == "__main__":
    main()
