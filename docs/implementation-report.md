# Remote-Ward — результаты аудита Windows

Нумерация соответствует заданию из 18 пунктов. Строки указаны для итоговой версии после разделения модулей. Решения по архитектуре записаны в [roadmap.md](../roadmap.md#итоги-аудита-windows), инструкции по запуску и настройке находятся в [readme.md](../readme.md).

<a id="wave-4-6-audit"></a>

## Оптимизации, отдельный курсор v3 и контрольные замеры · волны 4–6 (`8ff3108..6edd74d`)

Windows x64 MSVC, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Ryzen 7 5700X, NVIDIA GeForce RTX 2060 SUPER (драйвер `32.0.16.2147`). Диапазон `8ff3108..6edd74d` включает **12** коммитов на ветке `main` (`8ff3108..df01559` — 8 коммитов волны 4; `df01559..6edd74d` — 4 коммита волны 5; не отправлено в `origin`). Формат протокола v3 и MSRV `1.87` сохранены: существующие дискриминанты `ControlMessage` `0..=28` не менялись, новые варианты `[29]` и `[30]` добавлены строго в конец. Единственное изменение `Cargo.lock` (`0d0412f`) связано с включением `ring-accelerated` у `snow`: 0 добавленных или обновлённых крейтов, удалены 12 неиспользуемых крейтов pure-Rust AEAD. Физический `SendInput`, захват рабочего стола, установка драйверов, переключение дисплеев и запись в системный буфер обмена не выполнялись.

### Изменения по подсистемам

| Волна и коммиты | Подсистема | Ключевые изменения |
|---|---|---|
| Волна 4 · `0d0412f` | `core-transport`, `Cargo.lock` | `snow = { version = "0.10.3", default-features = false, features = ["ring-accelerated", "std"] }`; подтверждена связь `ring v0.17.14 -> snow v0.10.3 -> core-transport`. Удалены 12 неиспользуемых крейтов (`aead`, `aes`, `aes-gcm`, `chacha20`, `chacha20poly1305`, `cipher`, `ctr`, `ghash`, `inout`, `poly1305`, `polyval`, `universal-hash`), `tempfile 3.27.0` переразрешён с `getrandom 0.4.3` на уже зафиксированный `0.3.4` (`0.4.3` остался только для build-dep `jobserver`). Добавлена проба `noise_seal_open_throughput_probe` (`#[ignore]`). |
| Волна 4 · `d97f8da` | `core-protocol`, `client-app` | `ControlMessage::stream_request` всегда отправляет `ClientHelloWithRate` (дискриминант `13`, точный `video_kbps`) для `Native` и `ClientHelloWithSize` (`14`) для масштабированных потоков; `ClientHello` (`0`) и его тесты совместимости сохранены. Удалена недостижимая досылка `ChangeStreamSettings` из `handshake.rs::negotiate`. |
| Волна 4 · `789daef`, `df01559` | `host-encode`, `host-server` | Проверка `ID3D11Multithread::GetMultithreadProtected()` (возврат `EncodeError::Unsupported`), `context.Flush()` перед `MFCreateDXGISurfaceBuffer`, `DxgiSurfacePool` (емкость 4, потолок live 8 с `Busy`, `MFCreateTrackedSample` + `is_uniquely_owned`) при `MFT_INPUT_STREAM_DOES_NOT_ADDREF == 0`, 2-слотовый `StagingRing` с `D3D11_MAP_FLAG_DO_NOT_WAIT` и откатом к блокирующему `Map` только при `DXGI_ERROR_WAS_STILL_DRAWING`. `MftFactory::Dxgi` оставлен за `REMOTE_WARD_MFT_D3D11=1`. Добавлены `RetiredEncoder` (`Send + 'static`), реэкспорт в `host-encode/src/lib.rs` и `Pipeline::idle_take()`, чтобы `supervisor.rs::idle_video` сбрасывал кодировщик в `spawn_blocking` вне `video.lock()`. |
| Волна 4 · `198c7c9` | `host-server` (управление) | Посеансовый `CLIENT_KEYFRAME_COOLDOWN` (`250 мс`) для клиентских `RequestKeyframe` (не продлевает окно и не сбрасывает `automatic_refresh` при троттлинге, сбрасывается при смене сессии, отклоняет `sid == 0`). В `apply_local_cursor` вызов `keyframe_notify.notify_one()` выполняется вне `session_lifecycle_lock` при `updated == true`. |
| Волна 4 · `982d24d` | `client-app` (рендер, ввод, трей) | `PresentOutcome { Presented, Occluded, StillDrawing }` и `DXGI_PRESENT_DO_NOT_WAIT` (откат `ALLOW_TEARING | DO_NOT_WAIT -> ALLOW_TEARING` на `DXGI_ERROR_INVALID_CALL`; на `StillDrawing` без `suspend_video_input()`, повтор через `4 мс`). Ограниченный `InputSender` (`mpsc::channel(512)` + `try_send`, сброс движений мыши при глубине ≥ 256, все 512 слотов для дискретных событий и отпусканий; обновлена аннотация типа в тесте `shortcuts.rs`). Вынос `TrackPopupMenu` в поток `tray-menu` со скрытым окном-владельцем, `MenuOpenGuard` и доставкой `Event::Action(MenuAction)`. |
| Волна 4 · `049b0f5` | `client-app` (HUD, RTT) | Исправлен признак `video_stale` на здоровом статичном экране (`recovery.is_none()`, свежий `received_at < 2 с`, `fps == 0`, `video_kbps == 0`) — сохраняются последние корректные метрики `decode`/`render`; сбой и восстановление по-прежнему их скрывают. В `smooth_rtt_us` деление выполняется в `u64` до приведения к `u32`. Добавлены изолированные тесты раскладки HUD (320@2.0, 360@1.5, 480@1.25, длинные русские строки). |
| Волна 4 · `41967b4` | Скрипты и ресурсы | Добавлен `scripts/app.manifest` (`asInvoker`, Windows 10/11 `supportedOS`, `<ws2:longPathAware>true</ws2:longPathAware>`), подключён через `1 24 "app.manifest"` в `scripts/windows-resource.rc` и `scripts/windows-resource.rs` (`/i ../../scripts`, `rerun-if-changed`). Валидация `mt.exe` пройдена для исходника и встроенных манифестов `client-app.exe`, `host-server.exe` и `remote-ward-service.exe`. |
| Волна 5a · `ebe1774` | `core-protocol`, `host-capture` | `CAP_CURSOR = 1 << 1`, `MAX_CURSOR_DIM = 128`, `MAX_CURSOR_COMPRESSED_BYTES = 3584`; добавлены варианты `ControlMessage` `[29]` `CursorShape` и `[30]` `CursorState` с проверками в `validate()`/`validate_extension()` и маскированием байтов в `Debug` (`rgba_zstd_len`). В `host-capture`: `AcquiredFrame::pointer_shape` (`GetFramePointerShape`, лимит 1 МиБ, `MONOCHROME`/`COLOR`/`MASKED_COLOR` -> RGBA8, FNV-1a 64-бит `shape_id`) и `ScreenCaptureSession::start_timed_with_cursor` (при `separate_cursor = true` подавляются GDI `GetDC`/`DrawIconEx` и cursor-only видеокадры; впечённый путь без изменений). |
| Волна 5b · `c806413` | `host-server` (курсор) | Побитовое монотонное объединение `Capabilities` (чтобы `CAP_FILES` из `transfer.rs` не перекрывал `CAP_CURSOR`), активация только для DXGI и `!fallback_baked`. Асинхронный `spawn_cursor_sender` (zstd уровень 1 вне callback захвата, кэш `shape_id`, коалесценция движений 8 мс, немедленные фронты видимости, `CursorState` только после ненулевого `shape_id`, `pending_hide` и откат к впечённому курсору при ошибке/превышении 3584 Б или переходе DXGI -> WGC). Подключены все 7 точек запуска/перезапуска захвата; сброс кэша в `configure`/`retire_session`/`retire_for_shutdown`. |
| Волна 5b · `b7474dc`, `6edd74d` | `client-app`, `host-server/src/lib.rs` | Добавлен `decompress_bounded_zstd` (`window_log_max(20)` до 1 МиБ, `.take(exact_len + 1)`, защита от zip-bomb и несовпадения длины без новых зависимостей). Клиент рекламирует `CAP_CURSOR` независимо от opt-in `CAP_FILES`, сбрасывает состояние при разрыве. Общий `compute_letterbox_viewport`, ленивый `CursorPipeline` (straight-alpha `SRC_ALPHA`/`INV_SRC_ALPHA`, отрисовка после видео/`redraw_last_frame` и до `egui`), кэш текстуры по `shape_id` с освобождением в `leave_stream`, скрытие/возврат курсора ОС. Коммит `6edd74d` переносит `cursor_decompress_tests` в конец `session_runtime.rs` (правка для `clippy::items-after-test-module` при `--all-targets`). |

### Проверки CI на `6edd74d`

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --lib -- --skip tests::test_injector_creation
```

Все три команды и сканирование гигиены `git diff 8ff3108..HEAD -- crates scripts` завершились успешно (код 0, 0 запрещённых совпадений). Промежуточный прогон на `df01559` дал **552 прошли, 0 ошибок, 35 пропущены, 1 отфильтрован**. Итоговый прогон библиотечных тестов (на том же коде перед чистым переносом тестового модуля в `6edd74d`) — **567 прошли, 0 ошибок, 35 пропущены (`#[ignore]`), 1 отфильтрован**:

| Крейт | Прошло | Пропущено | Примечание |
|---|---:|---:|---|
| `client-app` | 178 | 19 | Включая HUD, ввод, трей, курсор, декодер, аудиоплеер |
| `core-protocol` | 36 | 0 | Включая `ClientHelloWithRate`, `CursorShape`/`CursorState` и границы |
| `core-transport` | 104 | 2 | `pacing_probe` и `noise_seal_open_throughput_probe` оставлены `#[ignore]` |
| `host-capture` | 25 | 0 | Включая преобразование указателей DXGI `MONOCHROME`/`COLOR`/`MASKED_COLOR` |
| `host-encode` | 55 | 11 | Включая `DxgiSurfacePool`, `StagingRing` и `RetiredEncoder` |
| `host-input` | 14 | 0 | `test_injector_creation` отфильтрован и помечен `#[ignore]` |
| `host-server` | 151 | 3 | Включая `CAP_CURSOR`, cooldown IDR и подпроцесс `protected_file_loopback` |
| `remote-ward-service` | 4 | 0 | Без регистрации в SCM |

В одном из промежуточных запусков `host-encode` зафиксирован единичный тайм-аут в существующем тесте `mft::tests::event_bridge_delivers_events_and_cancels_immediately_without_events` (`Timeout("MFT event")`); немедленный повтор и последующие прогоны на `df01559` и `6edd74d` прошли без ошибок.

### Волна 6 · безопасные локальные замеры на `6edd74d`

| Команда | Профиль | Итог | Наблюдённые значения |
|---|---|---|---|
| `cargo test --release --locked -p core-transport --test transport_stress --test assembly_cost -- --nocapture` | **release** | 6/6 + 1/1 | `assembly_cost`: `recycle=false` calls=`100`, p95 `115,4 мкс` (`peak_extra=524288`); `recycle=true` calls=`0`, p95 `93 мкс` (`peak_extra=0`). `transport_stress`: 1000 кадров (28 430 датаграмм, 30,90 МБ) за `28,51 мс` (`1083,92 МБ/с`, `35079,6 FPS`), packetize avg/p50/p95/p99 `6/2/23/84 мкс`, reassemble `11/5/46/65 мкс`; 1% потерь `200/200 (100,0%, 66 повторов)`; 5% потерь `1664/2000`, 336 сброшено; перестановка/дубли 100% побитно и rollover `u32::MAX` — ОК. |
| `cargo test --release --locked -p core-transport --lib -- --ignored --nocapture noise_seal_open_throughput_probe` | **release** | 1/1 | `seal+open 50000 x 1200 B` за `51,6639 мс` (`1107,6 МиБ/с`, `1033 нс/пакет`). Для справки: в test-профиле без `--release` (`opt-level = 1`) проба давала `562,7–576,4 МиБ/с` (`2033–1985 нс/пакет`). |
| `cargo test --locked -p host-encode --test d3d11_pipeline -- --ignored --test-threads=1` | **debug** | 9/9 (`3,50 с`) | Все 9 GPU-сценариев без захвата экрана, включая проверку отклонения незащищённого контекста `dxgi_mft_rejects_unprotected_hardware_context` и отложенное освобождение `idle_take`. |
| `cargo test --locked -p host-encode --lib mft::tests:: -- --ignored --test-threads=1 --nocapture` | **debug** | 2/2 (`0,54 с`) | `hardware_refresh` и `software_refresh` пройдены. |
| `cargo test --locked -p client-app --lib hevc_roundtrip -- --ignored --test-threads=1 --nocapture` | **debug** | 2/2 (`17,75 с`) | `Dxgi`: 1080p first `131 мс` / p95 `11,91 мс`, 720p `71 / 6,03`, 540p `59 / 6,21`, 1080p повтор `76 / 23,10`. `Hardware memory`: 1080p `134 / 16,99`, 720p `171 / 26,11`, 540p `104 / 31,75`, 1080p повтор `159 / 29,77`. |

> [!NOTE]
> `d3d11_pipeline`, `mft::tests::` и `hevc_roundtrip` запускались в профиле **debug** (без `--release`). Их времена нельзя напрямую сопоставлять с замерами в профиле `--release`. На той же конфигурации в волне 3 (`d947073`, также **debug**) `hevc_roundtrip` завершался за `21,77 с`.

### Оставшиеся пробелы

- **Два ПК и сеть:** разница CPU после перевода `snow` на `ring-accelerated`, фактический битрейт первого кадра и пара старый/новый клиент (`PROTO-04`), мышь 1000 Гц при ограниченном `InputSender`, задержка `Present` с `DXGI_PRESENT_DO_NOT_WAIT`, влияние вынесенного меню трея на видео, живой D3D11 HUD на статичном экране и при восстановлении, задержка `video.lock()` при переходе в простой, визуальный отдельный курсор DXGI и переподключения/Wi-Fi/VPN/звук/буфер обмена 100 МиБ.
- **Intel / AMD и аппаратные режимы:** проверка `MftFactory::Dxgi` (остаётся opt-in за `REMOTE_WARD_MFT_D3D11=1`), `DxgiSurfacePool` и 2-слотового `StagingRing` на Intel/AMD iGPU, отдельный курсор для WGC, сравнение качества MFT vs NVENC, 120–240 Гц WGC и Optimus.
- **Изолированный рабочий стол и VM:** физические тесты `SendInput`/UIPI (`#[ignore]`), установка и восстановление SudoVDA/VB-CABLE, служба Windows в SCM, Bluetooth HFP/5.1/7.1, `CF_HDROP > MAX_PATH` в Проводнике и сторонних программах (с новым манифестом `longPathAware`), проверка `KeePass`/`Bitwarden`/`1Password`, `cargo-audit`/дубли крейтов (`BUILD-03`) и полный прогон GitHub Actions.

<a id="wave-1-3-audit"></a>

## Комплексный аудит и исправления · волны 1–3 (`8fa1644..d947073`)

Windows x64 MSVC, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Ryzen 7 5700X, NVIDIA GeForce RTX 2060 SUPER (драйвер `32.0.16.2147`). Диапазон `8fa1644..d947073` включает 20 коммитов на ветке `main` без изменения формата протокола v3, MSRV `1.87`, зависимостей и `Cargo.lock`. Физический `SendInput`, захват рабочего стола, установка драйверов, переключение дисплеев и запись в системный буфер обмена не выполнялись.

### Изменения по подсистемам

| Волна и коммиты | Подсистема | Ключевые изменения |
|---|---|---|
| Волна 1 · `8863520` | `core-protocol` | Ограничение `ControlMessage` (4096 Б) и строгий хвост `VP` у `ServerHello`; `ControlMessage::validate()` (включая `NaN`/`Inf`); строгий `DatagramHeader::parse`; валидация `HostBeacon` (128 символов, кириллица, запрет управляющих/BiDi); лимит 32 нажатых клавиш и маска кнопок в `HeldInput`; `KeyframeReason::from(&str)`; `reject_trailing_bytes` и документация позиционного `bincode 1.3`. |
| Волна 1 · `4f218eb`, `c633cc8` | `core-transport` | Проверка `Window::would_accept` до AEAD и окно повторов 2048; `PendingPool` (16/2/15 с); снятие блокировок перед расшифровкой; `Control::send_to` с приоритетом `confirmed` (порядок `active -> confirmed`); `clear_active`/`clear_confirmed`; refcounted Win11 `ProcessPowerThrottling`; STUN IPv6, `SIO_UDP_NETRESET`, `IPV6_TCLASS`, повтор `WSAENOBUFS` в пробе полосы; дедупликация NACK (128 на IDR, 2x бюджет), кольцо 32 завершённых кадров, `rollback_unsent`, ранний NACK внутренних пропусков, `LossBreakdown`, `ReferenceQueue::is_waiting()`, одноблочный `NackBuffer`. |
| Волна 1 · `b2f997b`, `4da25c5` | `host-input` | Сериализация `Mutex<InputState>`, пакетный `inject_batch`, кэш виртуального экрана (500 мс), проверка `desired.is_valid()` в `validate_snapshot`, `#[ignore]` на `test_injector_creation`. |
| Волна 1 · `99add4f` | `host-capture` | Динамический `FrameRateGate` и досыл последнего кадра WGC, `CallbackFailureTracker=5`, `CaptureError` с HRESULT, `DuplicateOutput1` с откатом, `recreate` по LUID, `HighResTimer`/`StopEvent`/`MmcssGuard`, `OnceLock` QPC. |
| Волна 1 · `8b212f1`, `a8b0491`, `544e73e` | `host-encode` | Асинхронный `EventBridge` (`BeginGetEvent`/`EndGetEvent`), цикл `MFT_OUTPUT_DATA_BUFFER_INCOMPLETE`, RAII `BufferLock`/`MappedRead`, `alignment_mask`, `MF_MT_DEFAULT_STRIDE`, `CBR/LowDelayVBR` + CABAC, `CancelSignal` (150 мс); загрузка NVENC из `System32`, проверка `VendorId` и потери устройства, отключение `multiPass`/`TemporalAQ`/`lookahead`, кэш представлений и прямой SRV в `Processor` (`convert_into` без кэша, `convert_into_cached` для переиспользуемых текстур). |
| Волна 1 · `0fc3d7f`, `3da047c` | `host-server` (аудио и буфер) | `VirtualMicWriter`, 15 восстанавливаемых HRESULT, защита от петли VB-CABLE, `MmcssGuard`, даунмикс и антиалиасинг, `MAX_AUDIO_CHUNK_BYTES=1920`, фиксы `wait_done`/`clear_shared_queue`; вынос упаковки/распаковки и `CF_HDROP` в `clipboard-worker`, потоковые `pack_files`/`unpack_and_stage`, симметричный `tie_key`, проверки `pending_apply`, `GetDriveTypeW`/reparse/BiDi. |
| Волна 1 · `ef0cbae`, `b4de2cc`, `0d45031` | `client-app` (ввод и UI) | `hook_down`, отдельные скан-коды `Pause`/`NumLock`/`F13..F24`/`ScrollLock`/`IntlBackslash`, подавление синтетического AltGr `VK_LCONTROL`, защита SAS `0x53`; `ConfigWriter` (350 мс), `exe.parent()`, `GetUnicastIpAddressTable` в `spawn_blocking` (10 с), отмена пробы скорости, фиксы HUD/настроек/трея/проверки аргументов запуска, тест маяка на 128 Unicode-символов. |
| Волна 1 · `76dac96` | CI и скрипты | Сужение фич `tokio` (с сохранением `io-util` для `--locked`); в CI добавлены `timeout-minutes: 45`, `--tests` (с пропуском таймингового теста), `test-driver-stage.ps1` и `build-release.bat --workspace`; в `package.bat` — `DisableDelayedExpansion`, allowlist, `THIRD_PARTY_NOTICES.txt` и `SHA256SUMS.txt`; в `prepare-launch.ps1` — проверки существования и `ReparsePoint`. |
| Волна 2 · `eee29ce` | `host-encode` (конвейер) | `FactoryBreaker` (2..60 с / сброс за 10 с), `WORKER_DROP_WAIT=150ms`, `WorkerExitGuard`, обход 2 с паузы для срочных снижений, `MAX_REFRESH_MISSES=2`, `MAX_CONSECUTIVE_BUSY=30`, мгновенный выход на `DeviceLost`, вызов `convert_into_cached` только при `frame.reusable` и для `&snapshot`. `MftFactory::Dxgi` оставлен за `REMOTE_WARD_MFT_D3D11=1`. |
| Волна 2 · `adae196` | `host-server` (управление) | Выделен `control/input.rs` (`InputWorker` 128/64, барьер `Release`, `inject_batch`, `refresh_virtual_screen`); вынос `SwitchMonitor` и сброса `VirtualMicPlayer` (`spawn_blocking`) из блокировок; привязаны `clear_active`/`clear_confirmed`, `validate_incoming_control` и `VirtualMicPlayer::writer()`; `RecvErrorLimiter`, разделение `resize_task`, `SESSION_TAKEOVER_TIMEOUT`, буферы 4097/4121 Б, 64-seq окно для колеса, IPv6/CGNAT `is_local_lan_ip`. |
| Волна 2 · `a160bbd` | `host-server` (супервизор) | `rollback_capture_target` (CAS), `IdrRetry` (500 мс + `ReferenceQueue::is_waiting()`), `idle_video` в `spawn_blocking`, `snapshot_refresh_wait`, `CaptureBackoff` 1..16 с, сохранение `hidden` окон до восстановления, `AudioTx::restart()`, `send_session` и очистка пиров после `host_stopped`. |
| Волна 2 · `def291b` | `client-app` (декодер/рендер) | `SurfaceLease` с `Arc<MfStartupGuard>`, `IMFShutdown::Shutdown`, `ID3D11Multithread` на контексте, `DecoderProbe` на отдельном устройстве, `drain_with` до 8 кадров, сброс устаревшего aperture при смене coded size, удаление залипающего `needs_keyframe`, `checked_mul`/`checked_add` в `probe.rs`, `SetMaximumFrameLatency(1)`, 5-точечный `uniform_luma_level`, `leave_stream(false)`, unbind и кэш сэмплеров в `egui_painter`. |
| Волна 2 · `d947073` | `client-app` (сеанс и звук) | `MoveCoalescer` (4 мс / ≤250 Гц), `video_fresh` в `Recovery::tick`, общий `last_idr_request`, сброс сиротских P-кадров, привязка `ControlMessage::validate()`, буферы 4097 Б, 5 с откат кодека и 500 мс пауза пересоздания, EWMA RTT, `finish_tasks` (1 с) и 60 мс `exit_deadline`, `rcWork`-clamp HiDPI, `DXGI_STATUS_OCCLUDED`, отложенная инициализация D3D11 при автозапуске, ленивый YUV-пул, `volume == 0` fast-path и `250ms..=4s` backoff в `audio_player.rs`. |

### Проверки CI на `d947073`

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --lib --no-fail-fast -- --skip tests::test_injector_creation
```

Все три команды и сканирование гигиены `git diff 8fa1644..d947073 -- crates scripts` завершились успешно (код 0). Итог библиотечных тестов — **536 прошли, 0 ошибок, 34 пропущены (`#[ignore]`), 1 отфильтрован** (после волны 1 на `0d45031`: 498 прошли, 0 ошибок, 32 пропущены, 1 отфильтрован):

| Крейт | Прошло | Пропущено | Примечание |
|---|---:|---:|---|
| `client-app` | 165 | 19 | Включая HUD, ввод, декодер, аудиоплеер |
| `core-protocol` | 33 | 0 | Включая золотые примеры и границы |
| `core-transport` | 104 | 1 | `pacing_probe` оставлен `#[ignore]` |
| `host-capture` | 21 | 0 | Без переключения дисплеев |
| `host-encode` | 50 | 11 | Аппаратные тесты запускаются отдельно |
| `host-input` | 14 | 0 | `test_injector_creation` отфильтрован и помечен `#[ignore]` |
| `host-server` | 145 | 3 | Включая подпроцесс `protected_file_loopback` |
| `remote-ward-service` | 4 | 0 | Без регистрации в SCM |

### Волна 3 · безопасные локальные замеры на `d947073`

| Команда | Профиль | Итог | Наблюдённые значения |
|---|---|---|---|
| `cargo test --release --locked -p core-transport --test transport_stress --test assembly_cost -- --nocapture` | release | 6/6 + 1/1 | `assembly_cost`: `recycle=false` p95 `118,3 мкс` (`peak_extra=524288`), `recycle=true` p95 `89,2 мкс` (`peak_extra=0`). `transport_stress`: 1000 кадров (28 430 датаграмм, 30,90 МБ) за `32,04 мс` (`964,45 МБ/с`, `31213,1 FPS`), packetize p50/p95/p99 `2/28/62 мкс`, reassemble `5/45/84 мкс`; 1% потерь `200/200 (100,0%)`, 66 повторов; 5% потерь + грязный сброс `1664/2000 (83,2%)`; 15% потерь — 34 IDR, 0 без NACK; перестановка/дубли 50% и rollover `u32::MAX` — ОК. |
| `cargo test --release --locked -p core-transport --test congestion_profile -- --nocapture --test-threads=1` | release | 5/5 | 120 циклов / 14 400 отчётов, макс. восстановление `10 с` для обоих режимов. Средние `trend=false → true`: буфер 20 мс — загрузка `98,65 → 98,11%`, очередь `10,45 → 9,29 мс`, возврат `8,89 → 9,00 с`; 100 мс — `94,39 → 95,38%`, `22,60 → 19,01 мс`, `9,90 → 9,24 с`; 250 мс — `90,44 → 90,89%`, `42,90 → 41,44 мс`, `11,02 → 10,02 с`. |
| `cargo test --locked -p host-encode --lib synthetic_hardware_comparison -- --ignored --nocapture` | **debug** | 1/1 (`49,97 с`) | 30 FPS: `Nvenc` cold `105,13 мс` / p95 `43,43 мс` / `27,69 FPS`, `Hardware` `272,08 / 94,09 / 13,53`, `Software` `18,28 / 52,62 / 45,01`, Auto `Nvenc` (`57,85 / 57,02 мс`). 60 FPS: `Nvenc` `42,10 / 43,70 / 33,03`, `Hardware` `280,45 / 91,84 / 13,38`, `Software` `56,93 / 85,97 / 20,43`, Auto `Nvenc` (`89,42 / 57,12 мс`). 120 FPS: `Nvenc` `50,65 / 19,21 / 180,13`, `Hardware` `203,09 / 21,16 / 112,12`, `Software` `12,72 / 12,96 / 142,01`, Auto `Nvenc` (`23,08 / 12,43 мс`). |
| `cargo test --locked -p client-app --lib hevc_roundtrip -- --ignored --test-threads=1 --nocapture` | **debug** | 2/2 (`21,77 с`) | `dxgi`: 1080p `140 мс / p95 34,49 мс`, 720p `134 / 21,20`, 540p `88 / 20,72`, 1080p повторно `66 / 11,95`. `memory`: 1080p `115 / 14,96`, 720p `148 / 36,98`, 540p `236 / 39,02`, 1080p повторно `213 / 13,52`. |
| `cargo test --locked -p host-encode --test d3d11_pipeline -- --ignored --test-threads=1` | **debug** | 8/8 (`3,62 с`) | Все 8 GPU-сценариев пройдены без захвата экрана. |

> [!NOTE]
> Команды с `synthetic_hardware_comparison`, `hevc_roundtrip` и `d3d11_pipeline` выполнены в профиле **debug** (без `--release`). Их времена нельзя напрямую сопоставлять с замерами в профиле `--release` или автоматически считать сопоставимыми с результатами этапов 4–5 ниже (в документированных командах этих этапов флаг `--release` не указан).

### Оставшиеся пробелы и отложенные решения

- **Два ПК и сеть:** встречное направление ноутбук-хост ↔ ПК, реальные Wi-Fi/VPN, задержка мыши 1000 Гц, проба полосы на шаге 8, `qWAVE`/`SO_SNDBUF`, `NackBuffer`/`DecodeOrder` при 120–144 FPS и RTT 60–80 мс, живой D3D11 HUD и `Alt+Tab`/AltGr/Pause/HiDPI 150%, переподключение при потере Pong и передача файлов/буфера 100 МиБ.
- **Intel / AMD и аппаратные режимы:** MFT `EventBridge`/перезапуски/`MF_E_TRANSFORM_STREAM_CHANGE`, сравнение `staging` и `DXGI` (для `OPT-03` также нужны `GetMultithreadProtected()`, `Flush()`, пул текстур и `DO_NOT_WAIT` в `mft.rs`), пропускная способность `Processor` на iGPU, сравнение качества MFT vs NVENC, 120–240 Гц WGC и Optimus.
- **Изолированный рабочий стол и VM:** физические тесты `SendInput`/UIPI (`#[ignore]`), установка и восстановление SudoVDA/VB-CABLE, служба Windows в SCM, Bluetooth HFP/5.1/7.1, `CF_HDROP > MAX_PATH` и проверка `KeePass`/`Bitwarden`/`1Password`.
- **Отложенные и вне рамок модулей:** `PROTO-04` (эхо битрейта первого кадра для legacy `ClientHello`), `OPT-02` (`snow` сейчас без `ring`, переключение требует правки `core-transport/Cargo.toml` и замера CPU), `OPT-03` (`MftFactory::Dxgi` по умолчанию), `CAP-03` (потоковый курсор v3), `BUILD-03` (`cargo-audit`, дубли крейтов и `bincode 1.3`), `scripts/windows-resource.rc` (`longPathAware`), `app/session_runtime.rs` + `launcher/hud.rs` (`sample.received_at` на секундном тике статистики и расчёт `video_stale` на статичном экране), `tray.rs` (неблокирующее меню) и полный запуск GitHub Actions.

<a id="launcher-operations"></a>

## Сравнение с TailRemote · этап 9

Windows 11 Pro x64, Rust stable MSVC. Инструкции для пользователя находятся в [руководстве](../readme.md). Форматирование workspace и Clippy для всех целей client-app с запретом предупреждений прошли. Проверены 13 отдельных тестов Rust, включая моделирование раскладки egui при 880 × 580 и 1080 × 700.

| Изменение | Что проверено | Что осталось |
|---|---|---|
| Устройства, `66d60c9` | `scripts/test-driver-stage.ps1` прошёл в Windows PowerShell 5.1 и PowerShell 7.6. Диагностика обоих скриптов с `-Launcher` без установки вернула коды активного устройства и отсутствующего входа. Тест клиента проверил отказ при изменённом скрипте и различение причин ошибки. Три теста хоста проверили сохранение снимка и повтор восстановления дисплеев на модели. | На отдельном стенде проверить реальный отказ UAC, сбой загрузки, неподходящую подпись, успешную установку, повторное обнаружение и физические мониторы. |
| Пробуждение и ответ хоста, `28ccc22` и `42750e9` | Четыре теста проверили формат пакета, границы подсети, MAC на адрес и порт, отмену, задержку повторов, подтверждение протокола по защищённому UDP на одном ПК и таймаут. В core-transport проверен отказ при ответе старой версии. Запрос совместимости не посылает ClientHello и не начинает трансляцию. | Проверить реальный сон и пробуждение в LAN, включая отключённую сетевую карту и повторное подключение. Тесты не отправляли широковещательный пакет на физическое устройство. |
| Проверка обновлений, `42750e9` | Два теста обработки метаданных и отдельный запрос WinHTTP к GitHub. Репозиторий доступен, для последнего стабильного выпуска получен HTTP 404. При таком ответе версия не объявляется актуальной. | Проверить реальный опубликованный релиз. После настройки подписанной поставки реализовать проверку пакета, замену после завершения сеанса и откат. |

Проверки независимы. Установка службы, изменение правил сети и обновление программы не запускаются действиями диагностики. Формат протокола v3 сохранён.

<a id="windows-service"></a>

## Сравнение с TailRemote · этап 8

На Windows 11 Pro 10.0.26100 x64 с Rust 1.100.0 проверены диспетчер и процесс хоста из `df0b538`, интеграция лаунчера и трея из `6e624a1`, сценарии установки и поставки из `4b092ce`. [Граница доступа и приёмка](windows-service.md) определены до реализации в `3b70a6d`. Сетевой протокол v3 не менялся.

Диспетчер в SCM проверяет SID, состояние активной консоли и права. Рабочий процесс повторно проверяет номер сеанса, владельца событий и доступность обычного рабочего стола. При потере доступа он вызывает штатный путь остановки хоста. Буфер и передача файлов для такого процесса выключены. При зависании после периода ожидания закрывается объект задания Windows. Аварийное завершение не гарантирует отпускание ввода и восстановление дисплеев. При следующем запуске хост проверяет оставшийся снимок конфигурации.

| Проверка | Наблюдение |
|---|---|
| `cargo fmt --all -- --check` и Clippy с `--locked --all-targets -- -D warnings` для remote-ward-service, host-server и client-app | Прошли |
| `cargo test --locked -p remote-ward-service` | 6 тестов прошли. Проверены модель смены и блокировки сеанса, приоритет отзыва доступа, таймаут, задержки повторов, имена и владелец событий, отбрасывание устаревшего статуса |
| `cargo test --locked -p host-server --lib -- service_ close_waits_for_the_host` и `cargo test --locked -p client-app --lib service_` | 4 + 1 прошли. Проверены изоляция настроек и чтение DPAPI, эксклюзивная привязка и повторное открытие UDP-порта, ожидание остановки и доступность команды трея |
| Отладочные EXE без регистрации | Диспетчер вне SCM получил 1063, рабочий процесс отклонил номер сеанса 0 с кодом 21 |
| PowerShell | Проверка параметров Install с `-WhatIf` прошла в Windows PowerShell и PowerShell 7. Проверены состав ACL, генерация и расшифровка временного секрета DPAPI компьютера, удаление известных файлов с сохранением постороннего |

Установка в SCM, реальная смена рабочего стола и аккаунта, перезагрузка, сбой с активной трансляцией, удаление установленной службы, запуск упакованной сборки и проверка физических дисплеев не проводились. Первая версия предназначена для изолированной VM. Не считать локальные тесты подтверждением готовности хоста после входа.

<a id="files-v3"></a>

## Сравнение с TailRemote · этап 7

В `0158bf9` версия управления и заголовка медиа поднята до 3. Сохранены формат первого сообщения Noise, пролог и ключевая схема. Ответ Noise содержит защищённый байт версии 3. Клиент отклоняет ответ v2 с пустой нагрузкой, старый клиент не принимает удлинённый ответ. Версии повторно проверяются по ClientHello и ServerHello. Автоматического отката нет. Новые варианты bincode добавлены в конец списка. Обновлять и откатывать нужно сразу оба ПК.

В `6cf3708` согласование возможностей идёт после установки защищённого сеанса. Включённый клиент повторяет запрос до ответа хоста. На время сеанса фиксируется пересечение разрешений. Используется только бит 0 для передачи файлов. Неизвестные биты игнорируются, HDR и отчёты доставки выключены. Если клиент не запрашивает возможность, хост не начинает обмен. Лимиты и настройки общего буфера сохранены.

### Обмен

Обе стороны используют [один модуль](../crates/host-server/src/transfer.rs). Принимающий подтверждает предложение с именем, размером и числом записей. Идентификаторы клиента нечётные, хоста чётные. На сеанс допускается одна активная передача. Данные не попадают в общую очередь команд. Отдельный поток обслуживает диск и передачу. Входная очередь ограничена 128 сообщениями, окно отправителя и приёмника по 64 блока. Блок данных содержит до 1024 байт, полный пакет укладывается в 1280 байт с защитой и заголовками IPv6 и UDP. Подтверждение содержит первый недостающий индекс и маску. Повтор возможен через 250 мс. При потере последнего подтверждения получатель повторяет ответ без повторной публикации.

Бюджет пересчитывается каждые 250 мс по объёму исходящего трафика обеих линий. После резерва для управления и учёта прочего трафика передаче достаётся до половины остатка. Клиент учитывает лимит обратного канала 3 Мбит/с и резерв микрофона. При расчётном долге отправки от 8 мс выдача новых блоков приостанавливается. Одна пачка содержит максимум четыре блока. Это оценка, измерения пропускной способности физического маршрута здесь нет.

До 64 ГиБ и 10 000 записей с корнем, глубина до 32, имя до 255 кодовых единиц UTF-16. В памяти хранятся ограниченная опись и текущее окно. [Проверка путей](../crates/host-server/src/transfer/storage.rs) ограничивает накопители через [GetDriveTypeW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getdrivetypew), проверяет компоненты, точки повторной обработки и число жёстких ссылок. Проверяется [доступное пользователю место](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getdiskfreespaceexw). Данные поступают в собственную временную папку внутри выбранной. После проверки размеров и BLAKE3 по потоку имён, типов, длин и содержимого объект публикуется через [MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw) без замены. При штатном отказе или разрыве временные данные удаляются. После аварийного завершения процесса возможны остатки. Возобновления нет.

### Локальные проверки Windows x64 MSVC

- Бинарные образцы v2, обмен Hello в тестовой паре v2, защищённый обмен v3, отказ от старой версии, разные разрешения сторон, неверный сеанс и повторные команды. Старые исполняемые файлы отдельно не запускались.
- Два тестовых процесса на одном ПК передали папку с файлом 524 291 байт и пустой подпапкой, затем вернули файл и отменили следующую передачу. При синтетической нагрузке медиа каждый процесс получил 284 ответа Pong за прогон около 4,6 с. Это проверка работоспособности управления. Задержка показа и качество звука не измерялись.
- Архив Zstandard из 30 МиБ случайных данных прошёл модель с потерями, обратным порядком блоков и двойными подтверждениями. После распаковки хеш совпал. Отдельно проверены пустые объекты, Unicode, 250 мелких файлов, недопустимые пути, жёсткая ссылка, коллизии до и во время записи, имитация нехватки места, повреждение, разрыв и новый сеанс.
- Дисковый тест записал и перечитал 4 ГиБ + 123 байта с проверкой содержимого. Запускать отдельно при наличии места под две копии. HUD проверен изолированно с длинными именами, разными ширинами и масштабом. Остаются живой D3D11-сеанс на двух ПК, выбор пути, перетаскивание и интерактивная консоль.

```powershell
cargo test --locked -p core-protocol --lib
cargo test --locked -p core-transport --lib -- secure::tests egress::
cargo test --locked -p host-server --lib -- transfer:: failed_preparation_never_publishes_a_session server::control::
cargo test --locked -p host-server --lib transfer::storage::tests::large_file -- --ignored
cargo test --locked -p client-app --lib -- launcher::files launcher::hud launcher_tabs_fit_supported_widths app::handshake:: v3_rejects
```

<a id="abr-v2"></a>

## Сравнение с TailRemote · этап 6

В `57e8062` оставили протокол v2. По умолчанию хост применяет прежний алгоритм и параллельно считает [прогноз по RTT](../crates/core-transport/src/congestion/trend.rs) на тех же входных данных. Только основной регулятор меняет скорость отправки и запрашивает ключевой кадр. Прогноз не воспроизводит реакцию сети на другое решение. Для парного сравнения предусмотрены [режимы запуска и повтор записи](../tools/bench/README.md).

В обоих режимах клиент использует Pong один раз в пределах секунды. Хост отбрасывает запоздавший отчёт по уже проверенному номеру управляющего пакета внутри сеанса. При нулевом RTT или интервале вне 0,5–1,5 с битрейт не растёт, потери и восстановления по-прежнему могут его снизить. Постоянную задержку всех отчётов v2 обнаружить по интервалам нельзя. Размер `ClientStats` с префиксом остался 37 байт, с защитой 61 байт до UDP/IP. Поле `nack_sent_count` по-прежнему передаёт число восстановленных фрагментов. Отправки и запрошенные индексы считаются отдельно на клиенте.

В режиме `trend` при обычном пороге 15 мс два последовательных роста RTT минимум на 1,875 мс и превышение базы минимум на 7,5 мс дают ранний откат на 2,5% до основного порога. Применяется наиболее строгое ограничение по потерям, восстановлениям и задержке. При спокойной сети одиночный скачок не снижает битрейт, кроме скачка сразу после повышения скорости. Если после снижения скорости новый RTT сохраняется шесть чистых окон в пределах ±1,875 мс от скачка, хост допускает смену маршрута и обновляет базу. Постоянная внешняя очередь может дать такой же сигнал. Повышение разрешения по запросу клиента требует трёх последних устойчивых окон. Уменьшение и пользовательский предел сохранены.

### Локальные проверки Windows x64 MSVC

В [записи UDP на одном ПК](../crates/client-app/src/fixtures/abr-loopback.jsonl) 21 секундное окно, по 500 датаграмм с 1160 байтами данных, искусственная задержка ответа эхо, без потерь, джиттер в модели задан нулём. При всплеске RTT до 85,408 мс прежняя цель упала с 15 до 13,5 Мбит/с, новая осталась 15. При росте с 5,602 до 9,524 и 13,572 мс новая цель снизилась до 14,625 Мбит/с до потерь. При переходе к стабильным 55 мс на 17-м окне обновилась база. К концу записи цели составили 5,814 и 12,842 Мбит/с соответственно.

[Модель ступенчатого изменения полосы](../crates/core-transport/tests/congestion_profile.rs) использует секундный шаг, 128 сценариев на каждую ёмкость очереди для каждого алгоритма. В ячейках указаны средние для прежнего и нового алгоритмов. Время возврата считается после восстановления полосы.

| Буфер | Очередь, мс | Загрузка канала, % | Возврат к потолку, с |
|---|---:|---:|---:|
| 20 мс | 10,45 → 9,29 | 98,65 → 98,11 | 8,89 → 9,00 |
| 100 мс | 22,60 → 19,01 | 94,39 → 95,38 | 9,90 → 9,24 |
| 250 мс | 42,90 → 41,44 | 90,44 → 90,89 | 11,02 → 10,02 |

В отдельной модели с 120 сменами условий, всплесками потерь, пропусками RTT, простоями и повторами оба алгоритма за 14 400 отчётов вернулись к потолку максимум за 10 с чистой связи. Один запрос ключевого кадра на серию тяжёлых потерь.

### Нужны ли отчёты доставки v3

[Отдельный тест](../crates/core-transport/tests/delivery_model.rs) моделирует четыре часа на каждый вариант с шагом 100 мс. Канал 15 Мбит/с ограничен на 60 из каждых 120 с, буфер 100 мс. Третий вариант дополняет `trend` ранним ограничением по разности интервалов отправки и прибытия. Модель сопоставляет два номера и интервал приёма, хранит 16 отметок отправителя, отбрасывает старые и повторные данные, пропускает каждый 23-й отчёт. Перестановка, повторная отправка и переход номера через ноль проверены отдельно. Три 32-битных поля при частоте до 10 Гц дают до 120 дополнительных байт/с только данных отчёта, без обрамления, защиты и нумерации пакетов. В рабочий обмен они не входят.

В каждой ячейке сначала приведён прежний алгоритм, затем `trend`, затем модель с интервалами доставки. Средняя скорость включает время с восстановленной полосой.

| Полоса, Мбит/с | Средняя очередь, мс | Доставлено, кбит/с | Отсчёты с очередью свыше 50 мс |
|---|---:|---:|---:|
| 14,94 | 5,126 / 1,596 / 1,596 | 14 831 / 14 938 / 14 938 | 0 / 0 / 0 |
| 13,5 | 7,742 / 5,748 / 5,926 | 13 919 / 14 021 / 14 028 | 9 000 / 3 720 / 3 234 |
| 7,5 | 8,400 / 7,337 / 7,462 | 10 634 / 10 726 / 10 790 | 10 080 / 7 080 / 2 760 |

Частые отчёты сократили число больших очередей при резком падении полосы, но не улучшили среднюю очередь относительно `trend`. Модель не учитывает стоимость дополнительных пакетов в канале и не измеряет паузы показа или звук. Для решения о включении нужны длительные парные прогоны на двух ПК с тем же кодировщиком, сравнением полезной скорости, пауз, интервалов звука, PLC и опустошений буфера.

```powershell
cargo test --locked -p core-transport --test congestion_profile --test delivery_model -- --nocapture --test-threads=1
cargo run --locked -p client-app --example abr_replay -- crates/client-app/src/fixtures/abr-loopback.jsonl 15000
python -m unittest discover -s tools/bench
```

<a id="hevc-mft"></a>

## Сравнение с TailRemote · этап 5

В `a3244b0` хост поддерживает [HEVC Main 8 бит](https://learn.microsoft.com/en-us/windows/win32/medfound/h-265---hevc-video-encoder) через аппаратный MFT. [MFTEnum2](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenum2) ограничивает поиск адаптером захвата. Запуск и принудительный IDR проверяются до подтверждения сеанса. Для HEVC требуются VPS, SPS и PPS перед первым IDR. [Подготовка потока](../crates/host-encode/src/mft/bitstream.rs) принимает Annex B и четырёхбайтовые длины NAL, учитывает заголовки в лимите фрагментов. Программный MFT остаётся только для H.264.

### Локальные измерения

Windows x64 MSVC, NVIDIA GeForce RTX 2060 SUPER, драйвер 32.0.16.2147. На каждый размер заново открывался кодировщик на том же устройстве D3D11. Одноцветная текстура NV12, 8 Мбит/с, настройка 60 FPS, 120 последовательных запросов без ограничения темпа. Открытие измерено до первого IDR, p95 вызова кодирования взят по последним 60 кадрам. Все значения в мс.

| Размер по порядку запуска | Через память, открытие | Через память, p95 | DXGI, открытие | DXGI, p95 |
|---|---:|---:|---:|---:|
| 1920×1080 | 80 | 7,535 | 92 | 4,944 |
| 1280×720 | 80 | 3,821 | 68 | 3,607 |
| 960×540 | 70 | 3,030 | 39 | 1,921 |
| 1920×1080 повторно | 88 | 6,532 | 41 | 5,775 |

Через память хост копировал NV12 в промежуточную текстуру, затем в буфер MFT на CPU. В первой серии 1080p за последние 60 кадров p95 ожидания Map составил 0,492 мс, копирования на CPU 1,217 мс. При DXGI обе операции отсутствовали. Если MFT может удерживать образец, хост копирует текстуру на GPU. Стоимость этой операции входит в общее время. Отдельно в пробе с движущейся полосой BGRA 1080p, уменьшением до 720p и очередью обработки аппаратный MFT через память при 10 Мбит/с и цели 60 FPS показал p95 4,563 мс.

### Проверки

Для каждого размера и пути [тест клиента](../crates/client-app/src/decoder/hevc_roundtrip.rs) подал каждый из семи IDR в отдельный декодер. Проверены размеры и значения Y, U, V после старта, трёх принудительных обновлений и трёх изменений битрейта или FPS. Все 56 кадров декодированы. Если декодер удерживал кадр, тест завершал поток и запрашивал оставшийся вывод. Это проверяет независимость кадра, время до показа в живом сеансе не измерялось.

Тесты D3D11 проверили повтор из сохранённой текстуры после освобождения исходной, отказ при подмене устройства до преобразования и завершение старого поколения. Тесты согласования проверили отказ HEVC, повтор с H.264 и отмену. Пройдены регрессии аппаратного и программного MFT H.264, NVENC H.264 и проверка совместимости нового выходного типа. Следующие команды запускают проверки на совместимом ПК без захвата рабочего стола.

```powershell
$env:REMOTE_WARD_MFT_PROFILE = '1'
cargo test --locked -p client-app --lib hevc_roundtrip -- --ignored --test-threads=1 --nocapture
Remove-Item Env:REMOTE_WARD_MFT_PROFILE
cargo test --locked -p host-encode --lib synthetic_hevc_mft_comparison -- --ignored --nocapture
cargo test --locked -p host-encode --test d3d11_pipeline hevc_scaled -- --ignored
```

Для приёмки нужны независимые прогоны на Intel и AMD, реальная смена типа потока драйвером, WGC и Desktop Duplication, адаптация размера и переподключение двух ПК. Испытания второго GPU отложены до измерений, показывающих нехватку производительности на основном. Приоритет Auto и экспериментальный статус DXGI сохранены.

<a id="encoder-selection"></a>

## Сравнение с TailRemote · этап 4

Windows x64 MSVC, NVIDIA GeForce RTX 2060 SUPER, драйвер 32.0.16.2147. [Сравнение кодировщиков](../crates/host-encode/src/pipeline/selection.rs) в `09e8513`, [запуск и ограничение времени подготовки](../crates/host-server/src/server/encoder_setup.rs) в `00346a0`. Протокол v2, порядок Auto и явные настройки кодека сохранены. Измерения дают рекомендацию для одного профиля.

### Метод

Один процесс, отдельное устройство D3D11, синтетическая текстура BGRA 1920×1080 с движущейся полосой, преобразование в NV12 1280×720, H.264, 10 000 кбит/с на видео. Включён путь с очередью кодировщика, как для повторно используемых поверхностей WGC. Рабочий стол не захватывался. При [запуске из хоста](../readme.md#сравнение-кодировщиков) используются устройство и размеры реального источника, из общего битрейта вычитается тот же резерв, что и при подключении.

Замер открытия включает подготовку преобразования и пробный IDR с заголовками. Затем 30 кадров прогрева и 120 измеряемых кадров с запросом IDR в начале каждой серии. p95 — 114-е значение в отсортированной выборке от подачи текстуры до получения битового потока, включая копии, преобразование, очередь и ожидание GPU. Скорость — 120 кадров за полное время серии, с обновлением тестового рисунка и ожиданием результата каждого кадра. Это последовательная обработка без заданного интервала между кадрами. Неполная серия не даёт рекомендации.

Оценка равна большему из двух отношений — целевой FPS к измеренному и p95 к периоду кадра. Меньшее значение лучше. В пределах 5 % от лучшей оценки предпочтение получает кодирование на GPU захвата, затем учитывается исходный порядок при равных условиях. Если хотя бы один путь укладывается в бюджет, превышающие его варианты исключаются из выбора первого места. Порог 5 % выбран для начального сравнения.

### Результаты

Два запуска одного сценария, первый до уточнения отмены при открытии, второй на коде `09e8513`. Время открытия отражает создание нового кодировщика в процессе. Драйвер и системные кеши между опытами не сбрасывались.

| Цель FPS | Кодировщик | Открытие с IDR, мс · 1 / 2 | Кадров/с · 1 / 2 | p95, мс · 1 / 2 |
|---:|---|---:|---:|---:|
| 30 | NVENC | 88,63 / 88,66 | 102,50 / 89,62 | 25,23 / 30,83 |
| 30 | MFT аппаратный | 170,43 / 217,22 | 53,77 / 35,66 | 72,52 / 67,12 |
| 30 | MFT программный | 59,20 / 34,97 | 65,63 / 105,23 | 31,96 / 19,00 |
| 60 | NVENC | 14,14 / 13,68 | 119,71 / 128,85 | 21,24 / 25,09 |
| 60 | MFT аппаратный | 141,08 / 156,16 | 44,88 / 85,98 | 77,25 / 30,72 |
| 60 | MFT программный | 14,61 / 29,60 | 43,65 / 79,86 | 35,69 / 31,00 |
| 120 | NVENC | 20,07 / 16,19 | 46,76 / 123,50 | 37,47 / 22,38 |
| 120 | MFT аппаратный | 237,53 / 160,12 | 17,79 / 68,94 | 80,51 / 31,70 |
| 120 | MFT программный | 62,69 / 15,61 | 21,26 / 28,41 | 75,02 / 71,06 |

При 30 FPS в первом запуске лидировал NVENC, во втором программный MFT. При 60 и 120 FPS у NVENC лучший p95 в обоих запусках, но ни один путь не уложился в 16,67 и 8,33 мс соответственно. Во втором запуске два последовательных открытия через Auto дали NVENC во всех профилях. Для 30 FPS получено 31,50 и 13,10 мс, для 60 FPS — 17,48 и 20,90 мс, для 120 FPS — 26,13 и 65,13 мс. Это время подготовки без сети, декодирования и показа.

### Кеш и согласование

Кеш в памяти хранит одну рекомендацию для источника. Учитываются адаптеры и версии драйверов, способ захвата, размеры источника и потока, формат, кодек, FPS и интервал битрейта видео шириной 1000 кбит/с. Для идентификации используются [DXGI CheckInterfaceSupport](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiadapter-checkinterfacesupport) и [MFT_ENUM_ADAPTER_LUID](https://learn.microsoft.com/en-us/windows/win32/medfound/mft-enum-adapter-luid). В этих опытах адаптер аппаратного MFT установить не удалось. Путь с неизвестным GPU можно измерить, но его победа не кешируется.

При подключении хост сначала учитывает предложение декодеров клиента, открывает кодировщик в обычном порядке и заново проверяет IDR. В журнале `verified=true` означает совпадение проверенного пути с рекомендацией для текущего профиля. При смене источника, потере устройства или отказе рекомендованного варианта запись сбрасывается. Ожидание клиента не требует открытого кодировщика.

На подготовку отведено 3,5 с из 4 с обмена. Резерв 500 мс выбран для ответа и сети. Повтор того же предложения не продлевает срок. Изменённый набор кодеков после отказа декодера начинает новый обмен. При отмене или смене сеанса результат отбрасывается. Заблокированный системный вызов освобождает ресурсы после возврата из драйвера. Одновременно допускаются максимум два потока подготовки, включая задержавшиеся после отмены.

### Проверки и границы результата

Прошли 21 обычный тест host-encode, отдельное аппаратное сравнение, два теста IDR Media Foundation, девять тестов хоста и шесть тестов согласования клиента, включая реальное декодирование H.264 после отказа HEVC. Проверены отказ кешированного IDR, резервный путь, задержка первого кадра, дефицит пропускной способности, плохой p95, занятость, потеря устройства, отмена и опоздание на границе 4 с. Форматирование и Clippy затронутых пакетов прошли.

```powershell
cargo test --locked -p host-encode --lib
cargo test --locked -p host-encode --lib synthetic_hardware_comparison -- --ignored --nocapture
cargo test --locked -p host-encode --lib mft::tests:: -- --ignored --test-threads=1
cargo test --locked -p host-server --lib -- encoder_setup failed_preparation prepare_session codec_selection delayed_probe encoder_probe_matches
cargo test --locked -p client-app --lib app::handshake:: -- --include-ignored
```

Для ENC-01 и ENC-04 остаются отдельные проверки событий MFT, освобождения слотов, выравнивания и изменения битрейта. Для ENC-08 и OPT-23 нужны замеры на пути захвата, при смене размера и повторном подключении. На двух ПК с NVIDIA, Intel и AMD предстоит сравнить загрузку CPU/GPU, качество текста, стабильность 30/60/120 FPS и время до первого показа. Запуск через переменную окружения в живом сеансе не проверялся. До этих проверок Auto сохраняет прежний порядок.

<a id="video-watchdog"></a>

## Сравнение с TailRemote · этап 3

Windows x64 MSVC, один ПК, клиент `f16f3e1`. Протокол v2 и настройки не менялись. [Контроль показа](../crates/client-app/src/app/health.rs) использует секундные счётчики текущего поколения видеопотока. По ним клиент определяет вероятное место остановки. Если замер старше двух секунд или относится к другому поколению, клиент запрашивает свежий кадр без сброса ресурсов.

| Сценарий с искусственными часами | Проверенная реакция |
|---|---|
| Хост отвечает, пакетов видео нет | Запрос обновления сохраняет срок переподключения даже при неподвижном рабочем столе |
| Пакеты есть, сборка остановилась | Клиент учитывает пропуски и повторы фрагментов, даёт время на NACK и не дублирует уже отправленный запрос IDR |
| Кадры собраны, декодер не выдаёт изображение | Если нет ожидания опорного кадра, клиент один раз перезапускает декодер и запрашивает IDR |
| Декодирование идёт, показа нет | Для видимого окна клиент один раз инициирует восстановление рендера. В течение 350 мс после изменения размера он откладывает диагностику |
| Хост не отвечает | Контроль связи работает и при скрытом окне. По истечении срока срабатывает штатное переподключение |

Проверка начинается после 5 с простоя активного видео. Предупреждение появляется через 8 с, предельное время составляет 12 с. Локальные попытки не продлевают срок. Пока окно скрыто и хост отвечает, отсчёт для видео приостановлен. Восстановление завершается после успешного показа свежего кадра текущего поколения. Перерисовка HUD и кадр из старой очереди для этого не подходят.

Прошли 33 целевых теста, форматирование и Clippy. В изолированных тестах egui проверены меняющиеся показатели, длинные русские сообщения, ширина от 320 до 1920 логических пикселей, масштаб 100, 150 и 200 %, клавиатурный фокус. Отдельно проверены условия освобождения ввода и возврата захвата мыши.

```powershell
cargo fmt --all -- --check
cargo clippy --locked -p client-app --all-targets -- -D warnings
cargo test --locked -p client-app --lib -- launcher::hud:: app::health:: app::input_controller:: focus_loss_releases hud_without_mouse release_clears_both hud_and_monitor_controls mixed_paths decoded_frame_queue raw_frame_queue benchmark_window repair_matrix pipeline_reorder_burst incomplete_video_and_audio
```

### Что осталось проверить на двух ПК

1. Оставить рабочий стол неподвижным дольше 12 с. Проверить ответ на запрос обновления, затем начать движение и зафиксировать время до первого свежего кадра.
2. Свернуть окно дольше 12 с, вернуться через Alt+Tab, изменить размер и переключить монитор. Проверить отсутствие ложного сброса рендера. На изолированном тестовом рабочем столе открыть и закрыть HUD, проверить фокус и фактический возврат захвата мыши.
3. Прервать сеть сначала кратковременно, затем дольше 12 с. Сверить предупреждение, действие в HUD, переподключение и первый показ после возврата сети.
4. Отдельно зафиксировать реальный сбой D3D11, результат Present и восстановление изображения. Локально проверена модель состояний. Живой сеанс D3D11 и физический ввод не проверялись.

<a id="pacing-v2"></a>

## Сравнение с TailRemote · этап 2

Windows x64 MSVC, один ПК. Учёт направления `17f3415`, отправка и локальный тест `86f61ed`, замеры ввода и звука `5fdcf0d`, адаптация `b2b1be7`. Заданный битрейт, размер очередей, QoS и буферы рабочих сокетов оставлены прежними. Протокол v2 не менялся.

### Защищённый UDP на 127.0.0.1

[Проба](../crates/core-transport/src/secure/pacing_probe.rs) использует два локальных узла Noise, штатную отправку и сборку. В каждом варианте 60 синтетических IDR по 240 пакетов, период 50 мс, расписание для 144 FPS, бюджет 100 Мбит/с. На кадр приходится 303 360 защищённых байт. Приёмник пропускает оригинал фрагмента №2. После каждого кадра хост отправляет восемь повторов без ожидания обратного запроса. Параллельно идут 300 аудиодатаграмм с интервалом 10 мс и 300 встречных команд со счётчиком.

Сначала изменено расписание, затем только SO_SNDBUF. В таблице медианы перцентилей трёх прогонов в миллисекундах. Для аудио указаны интервалы после отправки и при приёме, для команды — время от вызова отправки до чтения на хосте. Для восстановления отсчёт начинается с первого принятого фрагмента и заканчивается сборкой IDR.

| Расписание и SO_SNDBUF | Звук TX p99 | Звук RX p99 | Команда p95 | Отправка IDR p95 | Отправка повторов p95 | Сборка с повтором p95 |
|---|---:|---:|---:|---:|---:|---:|
| Прежнее, 4 МиБ | 10,343 | 10,349 | 0,048 | 3,659 | 0,144 | 3,796 |
| Ограниченное, 4 МиБ | 10,345 | 10,326 | 0,061 | 6,358 | 0,354 | 6,314 |
| Ограниченное, 256 КиБ | 10,219 | 10,218 | 0,054 | 6,699 | 0,337 | 6,781 |

Все 540 кадров восстановлены. Ошибок отправки и дополнительных потерь нет. Диапазон p99 приёма звука при 4 МиБ составил 10,206–10,360 мс и 10,311–10,587 мс соответственно. Устойчивого выигрыша на loopback не видно. Цена ограничения для этого IDR по медиане p95 равна 2,699 мс. Уменьшение буфера не дало однозначного преимущества. Нагрузка синтетическая, порядок вариантов фиксированный. Проба не включает захват, кодеки, обратный путь NACK, физический ввод и показ.

### Модель канала и звуковой очереди

[Тест](../crates/host-server/src/audio/pacing_tests.rs) использует FIFO, 12 мкс на отправку датаграммы, 18 больших кадров за секунду, по восемь повторов, десять смещений звука с шагом 1 мс. Для аудио в модели отведено 224 защищённых байта на 10 мс. По вычисленным временам прихода пропускаем синтетическую тишину через Opus, AudioRx и Playback с частотой 48 кГц, шагом 1 мс и виртуальным буфером 30 мс.

| Мбит/с | FPS расписания | Пик пачки, байт | Интервал звука p99, мс | Опустошения за 10 серий |
|---:|---:|---:|---:|---:|
| 1000 | 60 | 60 672 → 24 016 | 10,000 → 10,003 | 0 → 0 |
| 1000 | 120 и 144 | 151 680 → 24 016 | 10,007 → 10,003 | 0 → 0 |
| 100 | 60 | 60 672 → 24 016 | 30,308 → 29,900 | 11 → 10 |
| 100 | 120 и 144 | 151 680 → 24 016 | 31,308 → 29,900 | 12 → 10 |

PLC равен нулю во всех вариантах. На 100 Мбит/с при 144 FPS максимум времени в очереди вместе с передачей пакета уменьшился с 22,054 до 20,270 мс. При такой нагрузке модель всё ещё показывает опустошения.

### Поведение при перегрузке

Хост и клиент отдельно учитывают фактически отправленные защищённые байты обоих сокетов. Расчётное время обслуживания остатка ограничено 250 мс, простой не даёт кредита. Оно служит сигналом перегрузки, фактическое заполнение буфера ОС может отличаться. От 30 мс уменьшается темп обмена буфером и файлами. От 60 мс хост берёт до четырёх индексов за запрос, по два за пачку. В обычных условиях пачка повторов содержит до четырёх пакетов при включённом звуке и до восьми без него. Через 50 мс ожидания в очереди хост снимает запрос. Блокировки истории и лимитов освобождаются до сетевого вызова.

Каждая пачка видео или повторов ограничена 24 КиБ. Перед следующим пакетом проверяется предел 350 мкс, текущий системный вызов может занять больше. Пауза между пачками одной отправки составляет минимум 160 мкс даже при опоздании. Аудио и управление используют независимые потоки или задачи. При частичной отправке учитывается успешный префикс, история неполного кадра удаляется. Очередь сохраняет уже готовый новый IDR либо сбрасывает зависимые кадры и запрашивает обновление.

В [модели регулятора](../crates/core-transport/tests/congestion_profile.rs) пройдены 384 профиля смены полосы и 14 400 секундных отчётов. Для очередей 20/100/250 мс средняя задержка составила 10,45/22,60/42,90 мс, среднее восстановление целевого битрейта — 8,89/9,90/11,02 с. Формула битрейта сохранена. На хосте повторный автоматический IDR разрешается после трёх чистых активных отчётов. Прямые запросы клиента проходят сразу. Отказ подготовки разрешения больше не вызывает IDR. Проверены замедление повторных повышений разрешения, отмена передачи, порядок отпусканий и изоляция очередей разных сеансов.

Для приёмки нужны [парные прогоны](../tools/bench/README.md) на двух ПК. Открыты физический звук и микрофон, задержка от нажатия до пикселя, видимые паузы и восстановление после реального обрыва. Для сравнения только расписания есть `REMOTE_WARD_PACING=legacy`. Для возврата всех политик к этапу 1 исходная ревизия — `91a1d89`.

<a id="repair-v2"></a>

## Сравнение с TailRemote · этап 1

Модель `ea0c56f`, история хоста `8b3b933`, клиент и счётчики `8b35a6d`. Windows x64 MSVC, виртуальное время. Повторить из корня проекта можно командой

```powershell
cargo test --locked -p client-app --lib -- repair_ --nocapture --test-threads=1
```

[Модель](../crates/client-app/src/app/repair_tests.rs) теряет средний из трёх фрагментов P-кадра №0 после IDR №`u32::MAX`. Задержка каждого направления равна RTT/2, опрос каждые 5 мс, шаг часов 1 мс. По первому запросу IDR хост формирует ключевой кадр на ближайшем доступном такте. В каждой ячейке указаны миллисекунды от первого принятого фрагмента повреждённого кадра до извлечения пригодного кадра из очереди декодера. Порядок значений — прежние сроки v2 / обычный режим / `extended`. Все варианты воспроизведены в одном тесте с одинаковыми потерями.

| RTT, мс | 60 FPS | 120 FPS | 144 FPS |
|---:|---:|---:|---:|
| 10 | 19 / 19 / 19 | 17 / 17 / 17 | 19 / 19 / 19 |
| 30 | 39 / 39 / 39 | 37 / 37 / 37 | 39 / 39 / 39 |
| 50 | 117 / 67 / 59 | 108 / 67 / 67 | 98 / 63 / 63 |
| 80 | 134 / 100 / 89 | 133 / 92 / 92 | 125 / 91 / 91 |
| 150 | 217 / 167 / 167 | 208 / 167 / 167 | 195 / 160 / 160 |
| 240 | 300 / 267 / 267 | 292 / 258 / 258 | 285 / 250 / 250 |

При RTT 10/30 мс каждый вариант отправил один NACK, получил один фрагмент и передал один восстановленный кадр декодеру. При 50/80 мс это удалось только в `extended` при 60 FPS. В остальных случаях новой политики зафиксирован один отказ от повтора и переход к IDR. В основной матрице промахов истории и поздних ответов нет. При отдельной потере первого NACK на 60 FPS и RTT 10 мс помог второй запрос, а при 30 мс клиент перешёл к IDR. Проверены также полное отсутствие кадра, запас на джиттер и декодирование, смена поколения, старые ключевые кадры и повтор на границе срока.

Максимальная нужная глубина равна шести кадрам, включая повреждённый. Например, при 60 FPS и RTT 80 мс кадр отправлен на 16-й мс, запрос пришёл на 105-й мс. В истории на пять кадров он уже вытеснен. Оставлены восемь кадров, до 150 мс с начала отправки и до 8 МиБ выделенной ёмкости буферов датаграмм. Лимиты остались на уровне 32 индексов за запрос и 64 за кадр. Размер очереди порядка декодирования остался равен шести. Формат v2 не менялся.

В модели очередь читается сразу. Затраты кодека, реальный канал управления, шифрование, отрисовка и физический показ не измерялись. По умолчанию сохранён предел сборки 50 мс. Для приёмки нужны [парные прогоны](../tools/bench/README.md) на двух ПК с одинаковыми сериями потерь, сравнением пауз, p95/p99 и возраста очередей на чистой LAN и длинном маршруте.

## Сравнение с TailRemote · этап 0

В [стенде](../tools/bench/README.md) используется rd-bench b6200ee, Python 3.13.15 и FFmpeg 9.1 на Windows x64. В клиенте ea6afc9 добавлена добровольная запись секундных метрик. Четыре теста экспорта и очередей и Clippy для client-app прошли. Проверены пять тестов Python, выдача страницы на 127.0.0.1 и сбор нагрузки процесса PowerShell. У него отсутствовали данные GPU.

Для каждой частоты 60, 120 и 144 FPS обработаны локальный контроль и три пары синтетических роликов 216×120 по 31 с. В каждой из девяти записей B анализатор нашёл одну заданную паузу в 333 мс. В остальных двенадцати записях пауз не обнаружено. Проверены метки при переходе через 65535 и SSIM с искусственным PNG. [Образец результата](../tools/bench/example.md) относится к 60 FPS.

Остаются открытыми калибровка захвата через gdigrab, запуск профилей на двух ПК, сверка счётчиков с реальной сессией, сравнение кодеков, устройств и двух продуктов, а также съёмка задержки от ввода до экрана. Сеть и рабочий стол для этих проверок не изменялись.

## Границы проверок

Состояние на 26.12.2026. [Реестр задач и команды локальной проверки](../REMOTE_WARD_EXECUTION.md#local-verification). Нумерация и результаты ниже этой таблицы относятся к предыдущим этапам.

| Сценарий | Локальная проверка | Данные с устройств и незавершённая проверка |
|---|---|---|
| Канал и переподключение | Модели проверяют расчёт скорости, потери, смену разрешения, таймауты и пять попыток подключения. Проба идёт от хоста к клиенту через порт управления UDP 48001 по умолчанию. | 25.12 записан один сеанс ПК → ноутбук длительностью 20 с без звука. Версия хоста неизвестна. Нужны одинаковые сборки в обе стороны, Ethernet, Wi-Fi и VPN, обрыв при движении и в покое, возврат полноэкранного видео и звука. |
| Битрейт и нагрузка | 384 варианта ограничения полосы и четыре часа модельного времени на одном регуляторе. Проверено равенство расчётов видеобюджета при подготовке и старте с системным звуком. | Нужен 30-минутный прогон с изменяющейся сценой по [§7.1](../roadmap.md#71-measurement-contract). Измерить фактический битрейт, паузы, рассинхронизацию, CPU/GPU, память и число открытых дескрипторов. |
| Приватный режим | Подставной драйвер, временные снимки, 100 циклов переключения, ошибки отката и повторный запуск модели. Логика возврата окон проверена с пустым списком. | Открыты аварийное завершение хоста при переключении, перезагрузка, возврат реальных мониторов с исходной раскладкой и частотой, работа через док-станцию и возврат свёрнутых окон. |
| Ввод и показ | В настройках доступны 15–144 FPS. Клиент учитывает показ кадра при восстановлении. | Нужны измерения задержки от ввода до экрана и проверка отпускания клавиш на изолированных рабочих столах. |

## P1. Поток и звук

| № | Что изменилось | Основной код и проверки |
|---|---|---|
| 1 | Защита контекста включается при создании устройства DXGI и при получении контекста WGC. Проверяется принадлежность текстуры, формат и размеры. По умолчанию WGC передаёт собственные поверхности рабочему потоку после Flush. Смена устройства инвалидирует старое поколение. Последний кадр хранится на GPU и повторно кодируется по запросу IDR при статичном экране. | [host-capture/wgc.rs:58](../crates/host-capture/src/wgc.rs#L58) [host-capture/dxgi.rs:95](../crates/host-capture/src/dxgi.rs#L95) [host-encode/nvenc.rs:930](../crates/host-encode/src/nvenc.rs#L930) [host-encode/pipeline.rs:99](../crates/host-encode/src/pipeline.rs#L99), [182](../crates/host-encode/src/pipeline.rs#L182), [359](../crates/host-encode/src/pipeline.rs#L359), [406](../crates/host-encode/src/pipeline.rs#L406) [host-encode/processor.rs:330](../crates/host-encode/src/processor.rs#L330) [host-encode/worker.rs:71](../crates/host-encode/src/worker.rs#L71), [163](../crates/host-encode/src/worker.rs#L163) [host-server/server/supervisor.rs:290](../crates/host-server/src/server/supervisor.rs#L290), [454](../crates/host-server/src/server/supervisor.rs#L454) |
| 2 | Поздние фрагменты опорных P-кадров принимаются после завершения более новых P-кадров. Ограничены размер фрагмента и срок действия защиты от скачка номера. IDR позволяет восстановить поток сразу. | [core-transport/reassembler.rs:268](../crates/core-transport/src/reassembler.rs#L268), [325](../crates/core-transport/src/reassembler.rs#L325), [377](../crates/core-transport/src/reassembler.rs#L377), [940](../crates/core-transport/src/reassembler.rs#L940), [1098](../crates/core-transport/src/reassembler.rs#L1098), [1150](../crates/core-transport/src/reassembler.rs#L1150) [client-app/app.rs:155](../crates/client-app/src/app.rs#L155) |
| 3 | Минимальный RTT переносится до сброса окна. В обратную связь включены восстановленные NACK пакеты. Хост отбрасывает нечисловые и бесконечные значения, забирает запрос ключевого кадра и выдерживает 500 мс между запросами ABR. | [core-transport/congestion.rs:157](../crates/core-transport/src/congestion.rs#L157), [407](../crates/core-transport/src/congestion.rs#L407), [425](../crates/core-transport/src/congestion.rs#L425) [core-transport/reassembler.rs:229](../crates/core-transport/src/reassembler.rs#L229) [client-app/app/session_runtime.rs:950](../crates/client-app/src/app/session_runtime.rs#L950) [host-server/server/control.rs:33](../crates/host-server/src/server/control.rs#L33), [463](../crates/host-server/src/server/control.rs#L463) |
| 4 | Пауза между группами пакетов рассчитывается по числу промежутков. Одна группа отправляется сразу. | [core-transport/pacer.rs:98](../crates/core-transport/src/pacer.rs#L98), [145](../crates/core-transport/src/pacer.rs#L145) |
| 5 | Полезная нагрузка 1160 байт. Вместе с заголовком 40 байт, защитой 24 байта и IPv6/UDP 48 байт получается 1272 байта. Сокеты запрашивают DSCP 34 (AF41). | [core-protocol/packet.rs:11](../crates/core-protocol/src/packet.rs#L11), [293](../crates/core-protocol/src/packet.rs#L293) [core-transport/socket.rs:147](../crates/core-transport/src/socket.rs#L147), [181](../crates/core-transport/src/socket.rs#L181) |
| 6 | Для обоих видеосокетов применяется оптимизация стандартного UDP-сокета, включая отключение SIO_UDP_CONNRESET. | [core-transport/socket.rs:201](../crates/core-transport/src/socket.rs#L201), [307](../crates/core-transport/src/socket.rs#L307) [host-server/server.rs:329](../crates/host-server/src/server.rs#L329) [client-app/app/session_runtime.rs:461](../crates/client-app/src/app/session_runtime.rs#L461) |
| 7 | Таймауты клиента и хоста согласованы на 12 и 15 с. До пяти попыток подключения в полноэкранном режиме. Счётчик сбрасывается после показа кадра. Подготовка сеанса получает согласованный FPS. В очередях вытесняется старейший ожидающий кадр. Уже занятые кодировщиком текстуры защищены от повторного использования. | [core-protocol/lib.rs:21](../crates/core-protocol/src/lib.rs#L21) [client-app/app/health.rs:97](../crates/client-app/src/app/health.rs#L97), [142](../crates/client-app/src/app/health.rs#L142) [client-app/app.rs:119](../crates/client-app/src/app.rs#L119), [235](../crates/client-app/src/app.rs#L235), [751](../crates/client-app/src/app.rs#L751), [1345](../crates/client-app/src/app.rs#L1345), [1394](../crates/client-app/src/app.rs#L1394) [host-server/server/session.rs:23](../crates/host-server/src/server/session.rs#L23), [293](../crates/host-server/src/server/session.rs#L293) [host-server/server/control.rs:193](../crates/host-server/src/server/control.rs#L193) [host-encode/worker.rs:82](../crates/host-encode/src/worker.rs#L82) [host-server/server/supervisor.rs:12](../crates/host-server/src/server/supervisor.rs#L12), [23](../crates/host-server/src/server/supervisor.rs#L23) |
| 8 | WASAPI записывает только доступные данные. Добавлены начальная буферизация, пересчёт частоты и затухание. При смене устройства захват перезапускается, повторы при восстанавливаемых ошибках не ограничены. Тишина пропускается. Состояние микрофона учитывает готовность захвата. Opus LowDelay, VBR, 48 кГц, 10 мс. Системный звук передаётся в стерео при 160 кбит/с, микрофон в моно при 64 кбит/с. Активные аудиопотоки с накладными расходами вычитаются из бюджета видео. | [host-server/audio.rs:22](../crates/host-server/src/audio.rs#L22), [111](../crates/host-server/src/audio.rs#L111), [183](../crates/host-server/src/audio.rs#L183), [221](../crates/host-server/src/audio.rs#L221) [host-server/audio_capture.rs:274](../crates/host-server/src/audio_capture.rs#L274), [393](../crates/host-server/src/audio_capture.rs#L393), [521](../crates/host-server/src/audio_capture.rs#L521), [835](../crates/host-server/src/audio_capture.rs#L835) [host-server/mic_output.rs:496](../crates/host-server/src/mic_output.rs#L496) [client-app/audio_player.rs:483](../crates/client-app/src/audio_player.rs#L483) [client-app/app.rs:406](../crates/client-app/src/app.rs#L406) [host-server/server/supervisor.rs:1016](../crates/host-server/src/server/supervisor.rs#L1016) |

## P2. Защита и надёжность

| № | Что изменилось | Основной код и проверки |
|---|---|---|
| 9 | Обмен [Noise NNpsk0](https://noiseprotocol.org/noise.html) через snow защищает управление, ввод и медиа. Раздельные счётчики и окна повторов, привязка отправки медиа к сеансу. Токен проверяется до блокирующей задачи и блокировки жизненного цикла. Ввод проверяется по sequence. Неизвестный кадр NACK расходует бюджет. Токены хоста и адресатов разделены, конфигурация перенесена в APPDATA. Хост в лаунчере и отдельный EXE учитывают адрес привязки, STUN и LAN. | [core-transport/secure.rs:18](../crates/core-transport/src/secure.rs#L18), [46](../crates/core-transport/src/secure.rs#L46), [152](../crates/core-transport/src/secure.rs#L152), [198](../crates/core-transport/src/secure.rs#L198), [255](../crates/core-transport/src/secure.rs#L255), [296](../crates/core-transport/src/secure.rs#L296), [343](../crates/core-transport/src/secure.rs#L343) [host-server/server/control.rs:101](../crates/host-server/src/server/control.rs#L101), [181](../crates/host-server/src/server/control.rs#L181) [host-server/server/session.rs:23](../crates/host-server/src/server/session.rs#L23), [135](../crates/host-server/src/server/session.rs#L135) [core-transport/sender.rs:398](../crates/core-transport/src/sender.rs#L398), [583](../crates/core-transport/src/sender.rs#L583) [client-app/config.rs:151](../crates/client-app/src/config.rs#L151), [283](../crates/client-app/src/config.rs#L283) [client-app/launcher/host.rs:163](../crates/client-app/src/launcher/host.rs#L163) [host-server/server.rs:67](../crates/host-server/src/server.rs#L67), [106](../crates/host-server/src/server.rs#L106), [726](../crates/host-server/src/server.rs#L726) |
| 10 | Снимок дисплеев сохраняется до переключения. Есть обработчик консоли, Drop, восстановление после аварии при запуске и повторы при изменении размера буфера. При ошибке восстановления виртуальный дисплей и снимок сохраняются для повторной попытки. | [host-server/virtual_display.rs:232](../crates/host-server/src/virtual_display.rs#L232), [500](../crates/host-server/src/virtual_display.rs#L500), [652](../crates/host-server/src/virtual_display.rs#L652), [681](../crates/host-server/src/virtual_display.rs#L681), [770](../crates/host-server/src/virtual_display.rs#L770), [799](../crates/host-server/src/virtual_display.rs#L799), [832](../crates/host-server/src/virtual_display.rs#L832), [882](../crates/host-server/src/virtual_display.rs#L882), [1280](../crates/host-server/src/virtual_display.rs#L1280) [host-server/server.rs:318](../crates/host-server/src/server.rs#L318) |
| 11 | Закреплены Apollo 0.4.6 и VB-CABLE Pack45. Проверяются SHA-256, подписи и отпечатки сертификатов. Запуск Sunshine не затрагивается. Исправлены рабочая папка, передача аргументов и запуск PowerShell. | [scripts/setup_sudovda.ps1:32](../scripts/setup_sudovda.ps1#L32), [102](../scripts/setup_sudovda.ps1#L102) [scripts/setup_vbcable.ps1:47](../scripts/setup_vbcable.ps1#L47), [58](../scripts/setup_vbcable.ps1#L58) [launcher.bat:6](../launcher.bat#L6), [20](../launcher.bat#L20), [50](../launcher.bat#L50) |
| 12 | Per-Monitor DPI V2, абсолютный SendInput для виртуального рабочего стола и отпускание только успешно нажатых клавиш и кнопок. DXGI рисует курсор и пересоздаёт устройство при потере. Вход NVENC проходит преобразование BGRA → NV12 BT.709 и при исходном разрешении. | [host-server/lib.rs:18](../crates/host-server/src/lib.rs#L18) [host-input/injector.rs:177](../crates/host-input/src/injector.rs#L177), [404](../crates/host-input/src/injector.rs#L404), [492](../crates/host-input/src/injector.rs#L492) [host-capture/session.rs:311](../crates/host-capture/src/session.rs#L311), [352](../crates/host-capture/src/session.rs#L352), [462](../crates/host-capture/src/session.rs#L462) [host-capture/dxgi.rs:248](../crates/host-capture/src/dxgi.rs#L248) [host-encode/pipeline.rs:115](../crates/host-encode/src/pipeline.rs#L115) [host-encode/processor.rs:221](../crates/host-encode/src/processor.rs#L221), [354](../crates/host-encode/src/processor.rs#L354) |
| 13 | События окна и атомарный флаг переключения монитора заменили ежемиллисекундный опрос. Таймер повышенной точности живёт вместе с сеансом. Сохранены поля журналов. Исправлены DACL мьютекса, активация окна и обработка контекстного меню трея. Ручной запуск и HKCU Run используют права пользователя. | [client-app/shortcuts.rs:137](../crates/client-app/src/shortcuts.rs#L137), [206](../crates/client-app/src/shortcuts.rs#L206) [client-app/app/window.rs:660](../crates/client-app/src/app/window.rs#L660) [client-app/app/session_runtime.rs:1145](../crates/client-app/src/app/session_runtime.rs#L1145) [host-server/server/supervisor.rs:483](../crates/host-server/src/server/supervisor.rs#L483) [client-app/log_buffer.rs:34](../crates/client-app/src/log_buffer.rs#L34) [client-app/tray.rs:39](../crates/client-app/src/tray.rs#L39), [147](../crates/client-app/src/tray.rs#L147), [185](../crates/client-app/src/tray.rs#L185), [239](../crates/client-app/src/tray.rs#L239) [client-app/windows_startup.rs:1](../crates/client-app/src/windows_startup.rs#L1) [launcher.bat:50](../launcher.bat#L50) |
| 14 | Завершение виртуального микрофона, сброс видео и обращения к буферу обмена вынесены из рабочих потоков Tokio. Ожидание остановки приёмника управления создаётся до проверки флага. | [host-server/mic_output.rs:529](../crates/host-server/src/mic_output.rs#L529) [host-server/server/supervisor.rs:1009](../crates/host-server/src/server/supervisor.rs#L1009) [host-server/clipboard.rs:107](../crates/host-server/src/clipboard.rs#L107), [117](../crates/host-server/src/clipboard.rs#L117) [client-app/app/session_runtime.rs:586](../crates/client-app/src/app/session_runtime.rs#L586), [592](../crates/client-app/src/app/session_runtime.rs#L592) [client-app/app.rs:439](../crates/client-app/src/app.rs#L439) |
| 15 | Адрес при первом запуске пуст. Скрипт упаковки включает обе лицензии и установщик VB-CABLE. Обновлены инструкции запуска и миграции. | [client-app/config.rs:168](../crates/client-app/src/config.rs#L168) [scripts/package.bat:44](../scripts/package.bat#L44) [readme.md:5](../readme.md#L5) |

## P3. Кодировщики, модули и проверки

| № | Что изменилось | Основной код и проверки |
|---|---|---|
| 16 | EncoderFactory проверяет реальный ключевой кадр. Порядок по умолчанию — NVENC, аппаратный H.264 MFT, затем [программный H.264 Microsoft](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder). Выбор ограничивается через REMOTE_WARD_ENCODER. MFT использует отдельный поток COM и копирование NV12 через CPU. | [host-encode/pipeline.rs:99](../crates/host-encode/src/pipeline.rs#L99), [277](../crates/host-encode/src/pipeline.rs#L277) [host-encode/mft.rs:46](../crates/host-encode/src/mft.rs#L46), [197](../crates/host-encode/src/mft.rs#L197), [243](../crates/host-encode/src/mft.rs#L243), [368](../crates/host-encode/src/mft.rs#L368), [469](../crates/host-encode/src/mft.rs#L469) [host-encode/tests/d3d11_pipeline.rs:166](../crates/host-encode/tests/d3d11_pipeline.rs#L166), [322](../crates/host-encode/tests/d3d11_pipeline.rs#L322), [396](../crates/host-encode/tests/d3d11_pipeline.rs#L396) |
| 17 | Сервер разделён на управление, подготовку сеанса, захват и обнаружение. В клиенте выделены окно, ввод и выполнение сеанса. Вкладки лаунчера и HUD вынесены отдельно. Владельцы хранят дескрипторы потоков и задач подключения, контролируют отмену и завершение. | [host-server/server/control.rs:8](../crates/host-server/src/server/control.rs#L8) [host-server/server/session.rs:23](../crates/host-server/src/server/session.rs#L23) [host-server/server/supervisor.rs:51](../crates/host-server/src/server/supervisor.rs#L51), [1134](../crates/host-server/src/server/supervisor.rs#L1134) [host-server/server/discovery.rs:3](../crates/host-server/src/server/discovery.rs#L3) [client-app/app/window.rs:276](../crates/client-app/src/app/window.rs#L276) [client-app/app/input_controller.rs:3](../crates/client-app/src/app/input_controller.rs#L3) [client-app/app/session_runtime.rs:137](../crates/client-app/src/app/session_runtime.rs#L137), [407](../crates/client-app/src/app/session_runtime.rs#L407) [client-app/app.rs:452](../crates/client-app/src/app.rs#L452), [718](../crates/client-app/src/app.rs#L718), [1032](../crates/client-app/src/app.rs#L1032) [client-app/launcher/connect.rs:3](../crates/client-app/src/launcher/connect.rs#L3) [client-app/launcher/host.rs:3](../crates/client-app/src/launcher/host.rs#L3) [client-app/launcher/settings.rs:3](../crates/client-app/src/launcher/settings.rs#L3) [client-app/launcher/diagnostics.rs:3](../crates/client-app/src/launcher/diagnostics.rs#L3) [client-app/launcher/hud.rs:31](../crates/client-app/src/launcher/hud.rs#L31) |
| 18 | Реальная инъекция ввода исключена из обычного прогона. Удалены пустые проверки захвата. Добавлен Windows CI. Сквозной тест использует RemoteWardHost, Handshake и декодер. Тест полосы измеряет защищённый UDP от хоста к клиенту до подключения, предлагает битрейт с запасом и применяет его по кнопке. | [host-input/tests/input_stress.rs:17](../crates/host-input/tests/input_stress.rs#L17), [160](../crates/host-input/tests/input_stress.rs#L160), [300](../crates/host-input/tests/input_stress.rs#L300) [host-capture/lib.rs:13](../crates/host-capture/src/lib.rs#L13) [.github/workflows/windows.yml:1](../.github/workflows/windows.yml#L1) [client-app/tests/e2e_loopback_stress.rs:19](../crates/client-app/tests/e2e_loopback_stress.rs#L19) [core-transport/bandwidth.rs:12](../crates/core-transport/src/bandwidth.rs#L12), [51](../crates/core-transport/src/bandwidth.rs#L51), [59](../crates/core-transport/src/bandwidth.rs#L59), [136](../crates/core-transport/src/bandwidth.rs#L136) [host-server/server/control.rs:163](../crates/host-server/src/server/control.rs#L163) [client-app/launcher/connect.rs:209](../crates/client-app/src/launcher/connect.rs#L209), [350](../crates/client-app/src/launcher/connect.rs#L350) [core-transport/tests/transport_stress.rs:249](../crates/core-transport/tests/transport_stress.rs#L249) |

## Стабилизация после P3

| Изменение | Реализация |
|---|---|
| Контроль видео при работающем канале управления, проверка отложенного кадра | [Состояние клиента](../crates/client-app/src/app/health.rs#L67), [отложенный кадр](../crates/host-server/src/server/supervisor.rs#L300), [отправка](../crates/host-server/src/server/supervisor.rs#L444) |
| Нестандартный видеопорт, проверка устойчивости первой ступени | [ServerHello](../crates/core-protocol/src/control.rs#L350), [клиент](../crates/client-app/src/app/session_runtime.rs#L546), [полоса](../crates/core-transport/src/bandwidth.rs#L47) |
| Защита токенов и миграция | [DPAPI](../crates/host-server/src/credentials.rs#L16), [обновление файла](../crates/host-server/src/credentials.rs#L112), [проверка повреждённого файла](../crates/host-server/src/credentials.rs#L147) |
| Сокращение копирований и повторное использование буферов MFT | [Перенос NV12](../crates/host-encode/src/mft.rs#L99), [обработка кадра](../crates/host-encode/src/mft.rs#L368) |
| Диагностика в HUD и автоматические проверки потери связи | [Показатели](../crates/client-app/src/app/session_runtime.rs#L954), [интерфейс](../crates/client-app/src/launcher.rs#L46), [повторное подключение](../crates/client-app/tests/e2e_loopback_stress.rs#L58) |

## Адаптация потока и профили

- Микрофон сохраняет номера пакетов между включениями. Клиент игнорирует запоздавшие подтверждения, показывает ожидание устройства и позволяет прекратить передачу. После потери виртуального кабеля хост очищает очередь и заново открывает устройство. [Microphone:277](../crates/client-app/src/app.rs#L277) · [MicStatusAck:705](../crates/client-app/src/app/session_runtime.rs#L705) · [supervise_output:315](../crates/host-server/src/mic_output.rs#L315) · [Модель сбоя кабеля:550](../crates/host-server/src/mic_output.rs#L550)
- В обоих направлениях запас звука зависит от коротких провалов и остатка данных в WASAPI. [Playback:22](../crates/host-server/src/audio.rs#L22) · [Повторный запуск Opus:298](../crates/host-server/src/audio.rs#L298)
- Клиент загружает отдельные настройки видео и звука для выбранного адреса. Общие поля старых конфигураций сохранены. [StreamProfile:80](../crates/client-app/src/config.rs#L80) · [Настройки:32](../crates/client-app/src/launcher/settings.rs#L32)
- Согласованный предел разрешения можно снижать и восстанавливать в активном сеансе. Проверка реакции на потери использует заданные последовательности наблюдений. В сквозном тесте команды смены размера посылаются явно. [AdaptiveResolution:4](../crates/client-app/src/app/resolution.rs#L4) · [resize:733](../crates/host-server/src/server/control.rs#L733) · [Проверка смены размера:172](../crates/client-app/tests/e2e_loopback_stress.rs#L172)
- Меню сеанса показывает разрешение и замеры захвата, кодирования и отрисовки вместе с RTT и временем декодирования. [FrameTime:33](../crates/host-capture/src/lib.rs#L33) · [StreamProbe:310](../crates/core-protocol/src/control.rs#L310) · [Показатели:27](../crates/client-app/src/launcher.rs#L27)

## Что проверено на предыдущих этапах

После каждого этапа выполнялись форматирование, Clippy и библиотечные тесты. Итоговый прогон на Windows x64 MSVC прошёл со следующими результатами.

| Команда или сценарий | Результат |
|---|---|
| `cargo fmt --all -- --check` и `cargo clippy --locked --workspace --all-targets -- -D warnings` | Без ошибок и предупреждений |
| `cargo build --locked --workspace` | Сборка профиля dev прошла |
| `cargo test --locked --workspace --lib` | 211 прошли, 13 пропущены по атрибуту ignore |
| `cargo test --locked --workspace --tests` | 219 прошли, 26 пропущены, включая библиотечные тесты |
| Стресс-тест транспорта | Шесть сценариев прошли. При 5% потерь и 10% потерь повторных пакетов после одной попытки восстановлено 1664 из 2000 кадров (83,2%). Для каждого кадра проверены пропуски и результат доставки, у собранных кадров сравнены байты. |
| Отдельные запуски с оборудованием на этапе стабилизации | Прошли 4 проверки MFT и BT.709, 5 проверок конвейера D3D11, 6 проверок декодера, переход с HEVC на AVC и захват WGC с NVENC. |
| Сквозной тест по 127.0.0.1 | Прошли режимы auto, nvenc, mft и software. В каждом режиме проверено декодирование при переходах 1280×720 → 960×540 → 1280×720 в одном сеансе. Проверены замер до подключения, согласование 30 FPS, два разных IDR, декодированное изображение согласованного размера и завершение хоста. Клиент также закрыл оба сокета без сообщения об отключении, через 2,5 с повторно подключился с новым идентификатором сеанса и снова декодировал изображение. Тест использует нестандартный порт видео. |

В ходе проверки исправлены два теста. Проверка перехода на AVC теперь подаёт поток с учётом частоты тестового ролика. Сценарий потерь 5% использует тот же сбор запросов NACK, что и клиент, включая хвостовые пакеты. Первая выборка из 200 кадров дала 77,5%. Выборка расширена в десять раз с сохранением исходного порога 80%.

## Ограничения и оставшиеся проверки

- Обе стороны нужно обновить вместе. При миграции из файла в рабочем каталоге формируется новый токен хоста. В профиле Windows токены защищены DPAPI при первом запуске новой версии. Исходный файл в старом рабочем каталоге может содержать открытые данные. Кодировка файла с DPAPI несовместима со старыми версиями. Внешний токен по-прежнему 64-битный. Независимая экспертиза защищённого транспорта не проводилась.
- Измерение относится к передаче от хоста к клиенту на порту управления. На двух ПК остаётся проверить Wi-Fi, VPN, разрыв связи, возврат полноэкранного сеанса и поведение битрейта при длительной нагрузке. Короткий замер по локальному адресу не характеризует интернет-канал.
- Проверен доступный на этом ПК аппаратный MFT. Работа на отдельных Intel и AMD, нагрузка CPU при длительном программном кодировании и задержка на движущемся рабочем столе требуют отдельного замера.
- Системные драйверы и сертификаты не устанавливались. Скрипту извлечения SudoVDA требуется 7-Zip либо готовый каталог драйвера. При отсутствии доверия Windows к закреплённой подписи установка прерывается. Аварийное восстановление дисплеев проверено на модели драйвера. Отключение реальных мониторов и завершение процесса во время переключения не воспроизводились.
- Не выполнялись тесты с инъекцией физических клавиш или мыши, интерактивная проверка трея, автозапуска и смены аудиоустройств, двухстороннее прослушивание с VB-CABLE. Для них нужны изолированный рабочий стол и подходящие устройства.
- Предыдущая версия прошла [Windows CI](https://github.com/TopMob/remote-ward/actions/runs/50546602678). Для этапа стабилизации проверки выполнены локально. Сборка релизного дистрибутива и публикация не выполнялись.
