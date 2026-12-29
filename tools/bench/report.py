import re
from statistics import median

from metrics import REPAIRS, SENT_NACKS, number
from video import REVISION, require

INTERVALS = ("interval_p50_ms", "interval_p95_ms", "interval_p99_ms")
MEASUREMENTS = ("delivered_fps", *INTERVALS, "freeze_count", "freeze_total_ms")
ENVIRONMENT = ("host_gpu", "client_gpu", "host_driver", "client_driver", "host_monitor",
               "client_monitor", "host_power", "client_power", "browser", "recorder")
VARIANT = ("product", "version", "sync", "codec", "target_kbps")


def order(pairs):
    return ["local"] + [f"{side}{n}" for n in range(1, pairs + 1)
                        for side in ("ab" if n % 2 else "ba")]


def validate_config(c):
    require(c["schema"] == 1 and c["rd_bench"] == REVISION, "Неверная версия стенда")
    require(type(c["synthetic"]) is bool, "Укажите тип измерения")
    require(type(c["pairs"]) is int and 3 <= c["pairs"] <= 100, "Нужно 3–100 пар")
    require(type(c["fps"]) is int and c["fps"] in (60, 120, 144), "Недопустимый FPS")
    for field in ("width", "height", "seconds", "warmup", "host_hz", "client_hz",
                  "host_dpi", "client_dpi"):
        require(type(c[field]) is int and c[field] > 0, "Проверьте " + field)
    require(min(c["host_hz"], c["client_hz"]) >= c["fps"], "Недостаточная частота монитора")
    require(c["warmup"] >= 10 and c["seconds"] >= (90 if c["profile"] == "step" else 30),
            "Нужны прогрев от 10 с и полная запись")
    require(c["profile"] in ("lan", "loss", "step", "burst", "mixed", "wifi", "vpn"),
            "Неизвестный сценарий")
    require(c["direction"] in ("down", "up", "both", "none") and
            type(c["seed"]) is int and c["seed"] >= 0 and number(c["rtt_ms"])
            and number(c["loss_pct"]) and c["loss_pct"] <= 100, "Проверьте параметры сети")
    if c["profile"] == "lan":
        require(not c["loss_pct"] and not c["rtt_ms"] and c["direction"] == "none",
                "Для LAN не задавайте искусственные потери и задержку")
    if c["profile"] in ("step", "loss", "burst"):
        require(c["direction"] != "none", "Нужно направление воздействия")
    for key in ENVIRONMENT:
        require(type(c[key]) is str and c[key].strip(), "Заполните " + key)
    for side in ("a", "b"):
        v = c[side]
        require(all(type(v[k]) is str and v[k].strip() for k in VARIANT[:-1])
                and v["codec"] in ("H264", "HEVC", "Auto")
                and (v["target_kbps"] is None or number(v["target_kbps"], 1)),
                "Заполните параметры " + side)
        require(all(re.fullmatch(r"[\w.+ -]{1,60}", v[k]) for k in ("product", "version")),
                "Укажите только название продукта и версию")
    require(c["a"]["codec"] == c["b"]["codec"], "Сравнивайте Auto и фиксированные кодеки отдельно")
    require(c["a"] != c["b"], "Укажите разные варианты A и B")


def validate_result(run, name, config):
    require(run["name"] == name and run["config"] == config, "Изменились условия опыта")
    require(number(run["start_ms"], 1), "Неверная метка начала записи")
    v = run["video"]
    require(number(v["seconds"]) and abs(v["seconds"] - config["seconds"]) <= 1 / config["fps"] + 0.001
            and type(v["frames"]) is int and v["frames"] >= v["seconds"] * config["fps"] * 0.99,
            "Длительность или частота записи не соответствует серии")
    for summary in (v["motion"], v["whole"]):
        require(all(number(summary[k]) for k in (*MEASUREMENTS, "decoded_frames", "unique_frames"))
                and 0 < summary["unique_frames"] <= summary["decoded_frames"] <= v["frames"]
                and summary["interval_p50_ms"] <= summary["interval_p95_ms"] <= summary["interval_p99_ms"],
                "Неверные метрики или перцентили")
    require(v["whole"]["decoded_frames"] == v["frames"], "Пропуски меток")
    mode = "ground_truth" if run["reference"] else "temporal_convergence"
    require(v["clarity"]["mode"] == mode, "Неверный режим SSIM")
    for item in v["clarity"]["samples"].values():
        ssim = item["ssim"]
        require(ssim is None or (number(ssim, -1) and ssim <= 1), "Некорректный SSIM")
    if name == "local":
        require(v["skipped_ids"] == 0 and not v["motion"]["freeze_count"]
                and v["motion"]["delivered_fps"] >= 0.98 * config["fps"], "Калибровка не пройдена")
        return
    require(number(run["kbps"], 1) and number(run["rtt_ms"])
            and run["codec"] in ("HEVC", "H264") and (run["input_ms"] is None or number(run["input_ms"])),
            "Укажите фактические параметры потока")
    require(config[name[0]]["codec"] in ("Auto", run["codec"]), "Кодек не совпадает с заданным")
    require(run["sizes"] and all(re.fullmatch(r"[1-9]\d{0,4}x[1-9]\d{0,4}", size)
                                 for size in run["sizes"]), "Укажите --stream-size ШИРИНАxВЫСОТА")
    if config["profile"] == "lan":
        require(run["sizes"] == [f'{config["width"]}x{config["height"]}'],
                "LAN требует постоянного размера 1:1")


def compare(config, runs):
    validate_config(config)
    expected = order(config["pairs"])
    require([r["name"] for r in runs] == expected, "Нужны калибровка и все пары AB/BA")
    for run in runs:
        validate_result(run, run["name"], config)
    require(all(b["start_ms"] >= a["start_ms"] + 1000 * a["video"]["seconds"] - 1
                for a, b in zip(runs, runs[1:])), "Проверьте порядок и пересечение записей")
    require(len({r["sha256"] for r in runs}) == len(runs), "Обнаружена повторная запись")
    require(len({r["reference"] for r in runs}) == 1, "Разные эталоны у прогонов")
    lines = ["# " + ("Синтетическая проверка" if config["synthetic"] else "Сравнение прогонов"),
             "", f'{config["profile"]} · {config["width"]}×{config["height"]} · {config["fps"]} FPS',
             "", *(f'- {s.upper()} — {config[s]["product"]} {config[s]["version"]}' for s in "ab"),
             "", "| Прогон | FPS | p50 | p95 | p99 | Пауз | Паузы, мс | Кодек и размер | кбит/с | RTT, мс | SSIM 500 мс |",
             "|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|"]
    for r in runs:
        video = r["video"]
        values = [video["motion"][k] for k in MEASUREMENTS]
        clarity = video["clarity"]["samples"].get("500ms", {}).get("ssim")
        stream = None if r["name"] == "local" else r["codec"] + " " + ", ".join(r["sizes"])
        row = [r["name"], *values, stream, r.get("kbps"), r.get("rtt_ms"), clarity]
        lines.append("| " + " | ".join(str(v) if v is not None else "—" for v in row) + " |")
    lines += ["", "Интервалы в мс. Пауза — более 200 мс во время движения.",
              "SSIM относительно кадра хоста." if runs[1]["reference"] else
              "SSIM отражает стабилизацию после прокрутки, эталона хоста нет.",
              "", "## Медиана и диапазон по парам", "",
              "| Метрика | A | B | B − A |", "|---|---:|---:|---:|"]
    by_name = {r["name"]: r["video"]["motion"] for r in runs}
    alerts = []

    def spread(values):
        return f"{median(values):.2f} [{min(values):.2f} … {max(values):.2f}]"

    for k in MEASUREMENTS:
        a, b = ([by_name[f"{side}{i}"][k] for i in range(1, config["pairs"] + 1)] for side in "ab")
        delta = [y - x for x, y in zip(a, b)]
        lines.append(f"| {k} | {spread(a)} | {spread(b)} | {spread(delta)} |")
        if k in INTERVALS[1:] and median(delta) > max(0.5, 0.05 * median(a)):
            alerts.append(f"Проверить регрессию {k}.")
    if config["profile"] == "lan":
        for r in runs[1:]:
            if r["video"]["motion"]["delivered_fps"] < 0.98 * config["fps"]:
                alerts.append(f'{r["name"]} ниже 98% целевого FPS.')
    lines.extend(["", *alerts])
    groups = [
        ("Счётчики клиента", "client", ("windows", "covered_ms", "startup_us", "raw_max_us", "decoded_max_us", "assembled",
                                     "decoded", "presented", "evicted", "lost_before", "missing",
                                     "expected", "audio_gap_ms", "plc", "underruns", "audio_drops")),
        ("Восстановление видео", "client", (*SENT_NACKS, "repaired", *REPAIRS)),
        ("Худшее окно звука и ввода", "client", ("max_window_audio_p99_us", "max_window_input_p95_us")),
        ("Хост", "host_load", ("cpu_pct", "gpu_peak_engine_pct", "working_set_mib")),
        ("Клиент", "viewer_load", ("cpu_pct", "gpu_peak_engine_pct", "working_set_mib")),
        ("От нажатия до изменения пикселя", None, ("input_ms",)),
    ]
    for title, field, keys in groups:
        rows = []
        for r in runs[1:]:
            section = r.get(field, {}) if field else r
            values = [section.get(key) for key in keys]
            require(all(v is None or number(v) for v in values), "Неверные данные " + title)
            if any(v is not None for v in values):
                rows.append("| " + r["name"] + " | " + " | ".join(
                    "—" if v is None else str(v) for v in values) + " |")
        if rows:
            lines.extend(["", "## " + title, "", "| Прогон | " + " | ".join(keys) + " |",
                          "|---|" + "---:|" * len(keys), *rows])
    return "\n".join(lines + [""])
