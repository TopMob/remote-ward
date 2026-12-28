# Remote-Ward — результаты аудита Windows

Нумерация соответствует заданию из 18 пунктов. Строки указаны для итоговой версии после разделения модулей. Решения по архитектуре записаны в [roadmap.md](../roadmap.md#итоги-аудита-windows), инструкции по запуску и настройке находятся в [readme.md](../readme.md).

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
