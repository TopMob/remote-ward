# Remote-Ward · план оптимизации и повышения стабильности

Основа плана — [ревью версии `3c3d3f1`](https://github.com/TopMob/remote-ward/tree/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0) от 20 декабря 2026 года для Windows x64 MSVC. План дополняет [общую дорожную карту](roadmap.md).

Сначала обеспечить надёжное управление и показ актуального изображения. Затем устранить лишние потери кадров и повторные передачи. Изменения нагрузки CPU, GPU и памяти оценивать на одинаковых сценах до и после правок.

| Этап | Задачи ревью | Когда этап завершён |
|---|---|---|
| 1. Стабильность управления | 1, 2, 4 | При потере события отпускания клавиша не залипает даже при непрерывных Ping. Медленный кодировщик не задерживает Disconnect. Пустая отрисовка не разрешает ввод |
| 2. Видеотранспорт | 6, 7, 8, 14 | Клиент восстанавливает порядок кадров и пропущенные фрагменты в пределах окна. После переполнения декодер не получает кадры без опорного. Снизилось число выделений памяти при тех же входных данных |
| 3. Восстановление сеанса | 3, 5, 13 | Система различает неподвижный экран и сбой захвата. Хост сообщает фактическое состояние мониторов. Кадры другого сеанса исключены |
| 4. Звук и сеть | 9, 10, 11, 12 | Захват восстанавливается после ошибки WASAPI. Перестановка пакетов в пределах запаса не вызывает подмену звука. Повтор старой команды не меняет состояние микрофона. Измерено влияние копирования на связь |
| 5. Производительность | 15, 16 | На одном оборудовании сопоставлены нагрузка и задержки до и после изменений, включая ожидание клиента и первый показ |

Номера задач сохранены из ревью. **P1** — 6 рисков потери управления или работоспособности. **P2** — 7 рисков ухудшения качества или лишней работы. Ещё 3 задачи посвящены оптимизации. Отметка в списке означает, что результат проверен по сценарию задачи. Ссылки на строки кода закреплены за исходной версией.

## Этап 1. Стабильность управления

- [x] **1 · P1 · Сверять состояние удерживаемых клавиш и кнопок мыши**

  **Результат.** До правки Ping мог сохранять удержание бессрочно. Проверены пропуск, перестановка, повторное нажатие, 30 снимков без повторной инъекции и смена сеанса на фиктивных данных. Интервал 100 мс, при полном прекращении подтверждений действует отдельный тайм-аут 2 с. Физический ввод не использовался.

  **По коду.** Представим, что хост принял нажатие Ctrl №10, затем движение мыши №12, затем отпускание №11. У всех событий общий номер последовательности. Хост отбрасывает №11, клиент отправляет его один раз. Ping приходит раз в секунду и обновляет время общей активности. Сброс после двух секунд простоя может так и не наступить. Потеря пакета даёт тот же результат.

  **Предлагаемое изменение.** Сверять удерживаемые клавиши и кнопки по периодическому снимку с номером последовательности. При открытии меню или потере фокуса немедленно отправлять пустой снимок. Устаревший снимок не должен отменять более новое нажатие. Движения мыши можно объединять отдельно, сохраняя порядок относительно кликов.

  **Проверка.** Фиктивный получатель ввода, непрерывные Ping, удаление и перестановка отпускания Ctrl и кнопки мыши, затем повторное нажатие. Настоящее длительное удержание должно сохраниться. При смене сеанса состояние обнуляется.

  Код · [session_runtime.rs#965](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L965) · [input.rs#52](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-protocol/src/input.rs#L52) · [control.rs#112](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L112) · [control.rs#157](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L157) · [control.rs#791](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L791) · [lib.rs#19](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-protocol/src/lib.rs#L19)

- [x] **2 · P1 · Сохранить отзывчивость управления и последний кадр при смене разрешения**

  **Результат.** До правки блокировалось чтение команд на всю пробу. Проверены отложенная на 500 мс ошибка и сохранение B на D3D11 WARP, отдельно Ping, отпускание и отмена по сеансу и поколению. Проба вне блокировок, результат старше 5 с отклоняется. Ожидание MFT ограничено 2 с. Зависший нативный вызов принудительно не прерывается. Сквозная проверка между ПК не проводилась.

  **По коду.** Обработчик StreamProbe ждёт завершения `spawn_blocking(resize)` внутри единственного цикла чтения управляющего сокета. В это время новые команды, отпускания, Ping и Disconnect остаются в сокете. При смене лимита кодировщик открывается и кодирует пробный кадр под блокировками сеанса и видео. При неудаче возможна ещё одна проба для отката. На пути MFT есть ожидание ответа без собственного срока. Похожая блокировка видео есть при первом согласовании.

  Параллельно обработчик захвата при занятой блокировке выходит до обновления снимка. Сценарий «на экране A → началась проба → появилось B → рабочий стол замер» может оставить A единственным снимком для повторной отправки даже после успеха пробы.

  **Предлагаемое изменение.** Один фоновый исполнитель для перенастройки, один последний ожидающий запрос. При публикации результата сверять сеанс и поколение, ограничить время ожидания и число незавершённых проб. Для последнего изображения нужен отдельный короткий участок синхронизации с собственной текстурой и проверкой поколения устройства.

  **Проверка.** Задержать пробу на 500 мс и затем заставить её завершиться ошибкой. Проверить обработку отпускания и Ping до завершения пробы, показ B после отката и невозможность применить старый результат после Disconnect.

  Код · [control.rs#55](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L55) · [control.rs#510](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L510) · [control.rs#849](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L849) · [session.rs#59](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/session.rs#L59) · [pipeline.rs#277](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/pipeline.rs#L277) · [mft.rs#170](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/mft.rs#L170) · [supervisor.rs#266](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L266) · [supervisor.rs#461](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L461)

- [x] **4 · P1 · Разрешать ввод только после успешной отрисовки и показа кадра**

  **Результат.** Пропуск отрисовки и ненулевой статус Present больше не подтверждают показ. Проверены три имитированных отказа при изменении размера, возврат к старому размеру и восемь тестов восстановления. Ошибки живой swap chain не инъецировались.

  **По коду.** Перед изменением размера рендерер сбрасывает целевую поверхность. При ошибке ResizeBuffers, GetBuffer или создания RTV без потери всего устройства клиент только пишет сообщение в журнал. Повтор со старым размером может завершиться досрочно. Без RTV метод `draw_quad` возвращает успех. Если Present также успешен, клиент засчитывает кадр, завершает восстановление и может разрешить ввод.

  **Предложение и проверка.** Явно различать показ, пропуск и ошибку. Повторно создавать отсутствующую поверхность даже при совпадающем размере. Имитировать отказ каждой операции и возврат старого размера. До реального вывода кадра счётчик показов и разрешение ввода должны оставаться неизменными.

  Код · [renderer.rs#455](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/renderer.rs#L455) · [renderer.rs#686](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/renderer.rs#L686) · [window.rs#216](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/window.rs#L216) · [window.rs#972](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/window.rs#L972) · [window.rs#1002](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/window.rs#L1002)

## Этап 2. Видеотранспорт

- [x] **6 · P1 · Принимать запоздалый кадр, пока очередь декодирования ещё его ждёт**

  **Результат.** До исправления тест получил только 100. После исправления все три кадра выданы ровно один раз в восьми комбинациях порядка, размера и перехода u32. Запрос IDR через 17 мс не потребовался.

  **Воспроизведено без сети.** Через пакетизатор и сборщик переданы три кадра одного сеанса. Кадр 100 ключевой, 101 и 102 зависимые. Все байты доставлены. Для очереди декодирования использованы 60 FPS и RTT 10 мс. Время истечения проверено на модельной отметке +17 мс.

  | Порядок | Байт на кадр | Собраны | Переданы к декодеру | Запрос нового IDR |
  |---|---:|---|---|---|
  | 100, 101, 102 | 100 | 100, 101, 102 | 100, 101, 102 | Нет |
  | 100, 102, 101 | 100 | 100, 102 | 100 | Да |
  | 100, 102, 101 | 2 500 | 100, 102 | 100 | Да |

  Когда до завершения 102 не пришло **ни одного** фрагмента 101, у сборщика нет записи для 101. Он отклоняет весь 101 как устаревший. Очередь ждёт именно его. Счётчик недостающих фрагментов в обеих перестановках равен нулю. Штатный тест перемешивает пакеты внутри кадра, а тест на запоздалое восстановление начинает сборку старого кадра заранее.

  **Предложение и проверка.** Согласовать окно приёма с последним отданным на декодирование кадром, хранить короткую историю уже завершённых номеров для защиты от дубликатов. После нового IDR старые кадры исключать. Добавить обе перестановки в тесты вместе с переходом через максимум u32. Ожидается выдача 100, 101, 102 ровно по одному разу при доставке в пределах окна.

  Код · [reassembler.rs#266](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L266) · [reassembler.rs#380](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L380) · [app.rs#191](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L191) · [app.rs#224](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L224) · [session_runtime.rs#1042](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L1042) · [transport_stress.rs#408](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/tests/transport_stress.rs#L408) · [transport_stress.rs#556](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/tests/transport_stress.rs#L556)

- [x] **7 · P2 · Исключить преждевременные повторы NACK для одних и тех же фрагментов**

  **Результат.** При потере первых 40 из 100 фрагментов модель RTT 10 и 30 мс дала 40 разных запросов вместо 64 на 32 индекса. В обоих случаях кадр собран без IDR. При RTT 80 мс и сроке 50 мс запросов нет, при потере потребуется новый IDR. Проверены лимиты отправителя.

  **Воспроизведено с фиктивным отправителем.** Из 100 фрагментов одного кадра удержаны первые 40. Пока ответ в пути, сборщик дважды запрашивает 0–31 с паузой 6 мс. Отправитель дважды возвращает по 32 пакета. После доставки 32 уникальных фрагментов запрос 32–39 получает **0 из 8**. На кадр уже израсходовано 64 повтора. На клиенте минимальный интервал 5 мс, у хоста 4 мс.

  **Предложение и проверка.** Сначала запрашивать ещё не запрошенные индексы. Повторять запрос того же индекса с учётом RTT и оставшегося времени жизни кадра. Сохранить жёсткие лимиты. В тесте сравнивать число уникальных восстановленных пакетов, общий объём повторов и частоту IDR при RTT 10, 30 и 80 мс. Если повтор уже не успеет, прекращать его до расходования канала.

  Код · [session_runtime.rs#89](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L89) · [reassembler.rs#580](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L580) · [sender.rs#19](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/sender.rs#L19) · [sender.rs#421](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/sender.rs#L421) · [session_runtime.rs#1005](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L1005)

- [x] **8 · P2 · Отбрасывать зависимые кадры после потери опорного кадра в обеих очередях**

  **Результат.** Проверены ёмкости 4 и 8. Переполнение теперь удаляет всю повреждённую цепочку, повторные P до IDR не ставятся в очередь. Новый IDR заменяет накопившиеся кадры. Проверены чтение до IDR и порядок после него.

  **Воспроизведено на очередях.** На хосте после добавления P4 в заполненную очередь [IDR0, P1, P2, P3] остаются P1–P4. IDR0 до отправителя и его кэша не дошёл. На клиенте при [IDR0, P1…P7] + P8 очередь просит IDR, но до его прихода первым извлекается P1. Сброс порядка приёма уже поставленные кадры не удаляет. Штатный тест клиента перед чтением сразу подаёт новый IDR.

  **Предложение и проверка.** После разрыва цепочки убрать зависимый префикс до следующего ключевого кадра. Если его нет, объединять запросы на восстановление и не передавать зависимые кадры. Проверить переполнение до и после нового IDR. Для уже декодированных изображений по-прежнему можно выбирать самое свежее.

  Код · [supervisor.rs#12](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L12) · [supervisor.rs#235](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L235) · [sender.rs#359](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/sender.rs#L359) · [app.rs#276](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L276) · [app.rs#1629](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L1629) · [session_runtime.rs#227](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L227)

- [x] **14 · Оптимизация · Возвращать буферы сжатых кадров после обработки**

  **Результат.** В `assembly_cost` после 10 прогревочных кадров чередуются 90 и 512 КиБ, два буфера остаются у потребителя. До изменений 9900 выделений, p95 965 мкс, дополнительный пик внутри сборки 798688 байт. С возвратом и пулом на 512 фрагментов получено 0 выделений, p95 205–336 мкс, дополнительный пик 0. Это не пик процесса. Пул данных и канал возврата ограничены суммарно 8 МиБ. Отдельный сплошной блок не вводился, выделения в этой серии уже устранены. Проверены возврат при вытеснении, чтении и закрытии и 6 стресс-тестов транспорта.

  **Измерено в изоляции.** У сборщика есть пул готовых кадров. Рабочий путь вызывает `process_packet` и передаёт владение в очередь. Возврата в `recycle_frame_buffer` в приложении нет. Стресс-тест повторного использования проверяет другой путь, через `process_packet_into`.

  Подсчитаны вызовы alloc и realloc внутри сборки 100 кадров после 10 прогревочных. Размер полезного фрагмента 1 160 байт. Пакеты создавались вне замера. В контрольном варианте буфер возвращался сразу после проверки размера. Это верхняя оценка эффекта от повторного использования без очередей и задержки декодера.

  | Размер кадра | Фрагментов | Текущий путь, выделений | С возвратом, выделений | Запрошено байт за 100 кадров, до → после |
  |---|---:|---:|---:|---:|
  | 90 КиБ | 80 | 100 | 0 | 9 216 000 → 0 |
  | 512 КиБ | 452 | 19 700 | 19 600 | 79 868 800 → 27 440 000 |

  Это сумма запрошенных объёмов за серию. По ней нельзя судить о пиковой памяти, выигрыше FPS или утечке. Во втором случае пул фрагментов вмещает 256 из 452, поэтому остаются 196 выделений на кадр.

  **Предложение.** Вернуть использованные буферы через ограниченный канал после декодирования и при вытеснении кадров. Ограничить совокупный объём пула. Затем сравнить с хранением фрагментов в общем блоке для крупных кадров. Измерять p95 времени сборки, число выделений и пик памяти при смешанном размере кадров.

  Код · [reassembler.rs#65](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L65) · [reassembler.rs#162](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L162) · [reassembler.rs#497](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/src/reassembler.rs#L497) · [session_runtime.rs#1176](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L1176) · [session_runtime.rs#276](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L276) · [transport_stress.rs#699](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-transport/tests/transport_stress.rs#L699)

## Этап 3. Восстановление сеанса

- [x] **3 · P1 · Отличать неподвижный экран от потери захвата DXGI**

  **Результат.** Исходная модель допускала 12 ложных обновлений за 60 с. На подменном потоке Timeout оставляет захват активным, AccessLost и ModeChanged завершают поколение. Супервизор блокирует снимки и ввод до новой привязки и повторно перечисляет мониторы. Проверка физического отключения дисплея не проводилась.

  **По коду и модели клиента.** После AccessLost метод `recreate` освобождает прежний объект дублирования и пытается открыть тот же выход. Если монитор недоступен, цикл продолжает попытки. Проверка `is_closed` видит только WGC. Когда устройство и ранее сохранённая текстура ещё пригодны, хост может отвечать на запросы новым кодированием старого снимка. Каждый показ продлевает состояние Live.

  **Результат модели.** После начального показа при получении Pong каждую секунду модель Recovery за 60 секунд запросила и получила 12 повторных показов. Итоговое состояние Live. В том же сценарии без повторных показов состояние Expired. Сбой на физическом мониторе не воспроизводился.

  **Предлагаемое изменение.** Отличать обычную тишину рабочего стола от ошибки источника. При потере выхода исключить старый снимок из подтверждений восстановления и уведомить сервер. Повторно выбрать доступный монитор с ограниченной частотой попыток. Для исправного неподвижного экрана оставить поддержку снимков.

  **Проверка.** На подменном источнике раздельно воспроизвести Timeout и серию AccessLost. Первое состояние допускает повтор снимка, второе требует свежего кадра нового поколения до возобновления управления.

  Код · [dxgi.rs#184](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-capture/src/dxgi.rs#L184) · [session.rs#346](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-capture/src/session.rs#L346) · [session.rs#427](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-capture/src/session.rs#L427) · [supervisor.rs#414](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L414) · [supervisor.rs#700](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L700) · [health.rs#120](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/health.rs#L120)

- [x] **5 · P1 · Согласовать статус приватного режима с реальным состоянием мониторов**

  **Результат.** На подменном драйвере проверены ошибка восстановления, сохранение виртуального экрана, переподключение до следующей попытки и успешный повтор. Задержка растёт от 1 до 32 с. HUD версии 2 получает отдельный признак ошибки. Топология Windows не менялась.

  **По коду.** После отключения клиента менеджер виртуального дисплея при ошибке восстановления намеренно сохраняет виртуальный режим и снимок топологии. Супервизор регистрирует ошибку, затем безусловно выставляет `privacy_display_enabled = false` и начинает захват как после успеха. При длительном сбое без клиента возможны повторные остановки и старты захвата. Новый клиент между попытками может увидеть ошибочный статус.

  **Предложение и проверка.** Публиковать фактическое состояние менеджера, отдельно показывать ошибку, повторять восстановление с увеличивающейся паузой. Расширить существующий тест с подменным драйвером до уровня супервизора, включив повторное подключение между ошибкой и успешным восстановлением.

  Код · [virtual_display.rs#673](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/virtual_display.rs#L673) · [virtual_display.rs#1280](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/virtual_display.rs#L1280) · [supervisor.rs#504](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L504) · [supervisor.rs#517](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L517) · [control.rs#468](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L468)

- [x] **13 · P2 · Исключить показ рабочего стола предыдущего сеанса**

  **Результат.** Проверены оба источника CPU/GPU. При выходе в лаунчер источник сбрасывается, ожидание нового потока рисует чёрный фон. При автоматическом восстановлении того же подключения кэш сохраняется. Проверки состояния и раскладки HUD изолированные.

  **По коду.** При выходе сбрасываются размеры, но рендерер сохраняет источник последнего кадра. Если до первого кадра другого компьютера рисуется уведомление об ожидании, вызывается повторная отрисовка последней текстуры. Затемнение под уведомлением полупрозрачное.

  **Предложение и проверка.** Сбрасывать кэш на окончательном выходе или привязать его к идентификатору сеанса. На сценарии «A → лаунчер → B с задержкой первого кадра» под уведомлением должен быть нейтральный фон. Отдельно проверить автоматическое восстановление того же соединения.

  Код · [app.rs#877](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L877) · [app.rs#655](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L655) · [window.rs#1057](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/window.rs#L1057) · [renderer.rs#676](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/renderer.rs#L676) · [hud.rs#10](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/launcher/hud.rs#L10)

## Этап 4. Звук и сеть

- [ ] **9 · P2 · Учитывать передачу буфера обмена в общем бюджете канала**

  **Результат.** Передача теперь вычитает свою долю из видеобюджета. Обратный канал ограничен отдельно. Минимум 16 кбит/с даёт пакет за 640 мс без намеренных пауз длиннее 10 с. В модели непрерывной нагрузки и мгновенных ACK на 1/3/10 Мбит/с p95 RTT без копирования 10 мс, с ним 21/14/12 мс. 64 фрагмента переданы за 8720/2356/664 мс. Опозданий свыше 20 мс и кадров старше 50 мс не было. Доля IDR и влияние реальной сети на звук и RTT в сеансе не измерены.

  **Расчёт по коду.** Планировщик буфера выдаёт до четырёх фрагментов по 1 080 байт каждые 4 мс, при замедлении — один каждые 8 мс. Расчётные потолки составляют 8,64 и 1,08 Мбит/с полезных данных без заголовков. Фактический темп зависит от подтверждений, потерь и расписания потоков. Хост вычитает из бюджета видео резерв для звука. Передача буфера идёт отдельно. При копировании с хоста даже замедленный режим способен занять канал 1 Мбит/с.

  **Предложение и проверка.** Выделять передаче остаточную полосу отдельно по направлениям с приоритетом команд, звука и своевременной доставки видео. Учесть десятисекундный тайм-аут прогресса при намеренных паузах. Сравнить 1, 3 и 10 Мбит/с с копированием и без него, измерить p95 RTT, опоздания аудио, долю IDR и время передачи.

  Код · [transfer.rs#4](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/clipboard/transfer.rs#L4) · [transfer.rs#45](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/clipboard/transfer.rs#L45) · [clipboard.rs#111](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/clipboard.rs#L111) · [clipboard.rs#234](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/clipboard.rs#L234) · [supervisor.rs#1023](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L1023)

- [x] **10 · P2 · Восстанавливать захват WASAPI при отказе событийного режима**

  **Результат.** Имитированы отдельные отказы Initialize и SetEventHandle. В обоих случаях повтор использует новый клиент без EVENTCALLBACK. Проверено, что флаг готовности для интерфейса устанавливается только после успешного Start. Реальные записи звука не выполнялись.

  **По коду и документации.** Если SetEventHandle не удался, переключается только локальный флаг. Поток остаётся инициализированным в событийном режиме. Метод [IAudioClient::Start](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient-start) может вернуть AUDCLNT_E_EVENTHANDLE_NOT_SET. Этот код не входит в список временных ошибок. Ветка Fatal завершает поток захвата. Риск относится и к микрофону, и к системному звуку.

  **Предложение и проверка.** При переходе на опрос открывать новый IAudioClient без EVENTCALLBACK, как на пути воспроизведения. Учесть требования [IAudioClient::Initialize](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient-initialize). Подменить два отказа отдельно, при Initialize и при SetEventHandle, и проверить состояние устройства в интерфейсе после повторного запуска.

  Код · [audio_capture.rs#853](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L853) · [audio_capture.rs#905](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L905) · [audio_capture.rs#928](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L928) · [audio_capture.rs#453](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L453) · [audio_capture.rs#741](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L741) · [audio_capture.rs#152](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio_capture.rs#L152)

- [x] **11 · P2 · Упорядочивать пакеты Opus до маскировки потерь**

  **Результат.** На реальном кодеке Opus в обе стороны 0, 2, 1 теперь выдаёт 1, 0, 2 блока без замещения. На модельных часах потерянный пакет заменён через 10 мс, до срока замещений нет. Проверены дубликаты и длинная пауза. Приёмники обслуживают срок и при отсутствии следующего пакета.

  **Воспроизведено на Opus в обе стороны.** Для трёх синтетических пакетов по 10 мс с индексами 0, 1, 2 каждый вызов выдавал по одному звуковому блоку без замещений. В порядке 0, 2, 1 число блоков на вызов составило 1, 2, 0. При получении 2 декодер уже сгенерировал замену 1, а запоздалый оригинал отбросил. Проигрыватель буферизует уже декодированный звук, поэтому его запас не помогает восстановить порядок пакетов.

  **Предложение и проверка.** Упорядочивать пакеты Opus перед декодированием в рамках уже имеющегося запаса воспроизведения. Синтезировать замену только по истечении времени ожидания. Проверить перестановку, реальную потерю и длинную паузу в обе стороны, сохранив верхнюю границу задержки.

  Код · [audio.rs#281](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio.rs#L281) · [audio.rs#294](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/audio.rs#L294) · [session_runtime.rs#1152](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L1152) · [server.rs#405](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server.rs#L405)

- [ ] **12 · P2 · Защитить переключение микрофона от запоздалых команд**

  **По коду.** В команде и подтверждении есть идентификатор сеанса, но нет номера переключения. Если после успешного повторного включения придёт задержанный повтор выключения, хост закроет устройство. При следующем отчёте с `mic_ready = None` клиент перейдёт в ожидание. Захват на клиенте уже идёт, а повтор команды привязан к запросу, снятому после подтверждения.

  **Предложение и проверка.** Сверять подтверждённое и желаемое состояние. Привязать запрос и ответ к поколению команды. Различать отсутствие устройства и восстановление существующего выхода. В тесте переставить повтор выключения за следующее подтверждённое включение.

  Код · [control.rs#334](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/core-protocol/src/control.rs#L334) · [control.rs#680](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/control.rs#L680) · [session_runtime.rs#735](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L735) · [session_runtime.rs#758](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L758) · [session_runtime.rs#877](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app/session_runtime.rs#L877) · [app.rs#330](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/client-app/src/app.rs#L330)

## Этап 5. Производительность

- [ ] **15 · Оптимизация · Снизить нагрузку на GPU в ожидании клиента**

  **Оценка по коду.** Даже без клиента хост копирует очередную входную текстуру BGRA в снимок. Кадры WGC, отсеянные ограничением частоты, тоже копируются. При 3 840 × 2 160 и 60 фактических обновлениях в секунду только размер копируемых данных составляет около 1,99 ГБ/с. Это расчёт полезного объёма для движущегося рабочего стола. Загрузку GPU нужно измерить отдельно. При первой привязке есть ещё одна копия того же кадра.

  **Предложение.** Начать с устранения двойной копии на привязке. Затем сравнить текущий режим с ограничением частоты самого источника в ожидании клиента, где это доступно. Нельзя просто пропускать последнее изменение. Проверить статический старт, единственное обновление перед тишиной, возврат из простоя, стоимость GPU и задержку первого кадра.

  Код · [supervisor.rs#281](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L281) · [supervisor.rs#295](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L295) · [supervisor.rs#305](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-server/src/server/supervisor.rs#L305) · [pipeline.rs#225](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/pipeline.rs#L225) · [pipeline.rs#237](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/pipeline.rs#L237) · [pipeline.rs#365](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/pipeline.rs#L365)

- [ ] **16 · Оптимизация · Измерить стоимость чтения видеопамяти в Media Foundation и проверить прямую передачу текстур**

  **По коду.** Для аппаратного и программного MFT перед кодированием данные NV12 копируются в промежуточную текстуру. Затем сразу вызывается Map для чтения и выполняется копирование в память образца. На 1080p60 один проход по NV12 соответствует примерно 187 МБ/с полезных данных. Продолжительность ожидания GPU на конкретном адаптере неизвестна.

  **Предложение.** Замерить раздельно ожидание Map, копирование и обработку MFT. Для совместимого оборудования проверить подачу поверхности D3D11 напрямую. Сохранить резервный путь через память и сравнить p95, загрузку CPU, корректность цвета и время восстановления после сброса устройства. Результаты NVENC учитывать отдельно.

  Код · [pipeline.rs#104](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/pipeline.rs#L104) · [mft.rs#64](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/mft.rs#L64) · [mft.rs#108](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/mft.rs#L108) · [mft.rs#243](https://github.com/TopMob/remote-ward/blob/3c3d3f128e39f56faf745b1996b0ece2dfdb63f0/crates/host-encode/src/mft.rs#L243)

## Метрики и совместимость

В начале каждого этапа зафиксировать исходные метрики. Для видео полезны p50/p95/p99 времени до первого показа, возраст кадра при передаче декодеру, число пропусков по причинам и IDR в минуту. Для управления — p95/p99 задержки обработки команды и время до сверки удерживаемых кнопок. Для звука — число замещённых пакетов и опустошений очереди. Сопоставлять одинаковые режимы разрешения, FPS, кодировщика и канала.

Изменения сообщений для пунктов 1 и 12 требуют согласования обоих концов. Сохранить индексы bincode, ограничения размеров, проверку сеанса и включение функций по выбору пользователя. Для новых сообщений определить совместимость и поведение при смешанных версиях до выпуска.

## Исходные результаты ревью на 3c3d3f1

Эти проверки выполнены до начала работ по плану. Для аппаратных и сквозных проверок см. [условия запуска](readme.md#проверка).

- `cargo test --locked -p core-transport --test transport_stress` — 6 из 6.
- `cargo test --locked -p host-server --lib -- audio::tests:: failed_restore_retains_virtual_and_snapshot_for_retry sender_keeps_four_latest_in_order bounded_packets_recover_reordering_duplicates_loss_and_missing_ack` — 11 из 11, ещё 34 теста исключены фильтром.
- Отдельные временные проверки использовали собранные библиотеки транспорта и протокола, а также извлечённые из текущих исходников реализации очередей, Recovery и обработки Opus. Проверены порядок целых кадров, лимит NACK без сетевого сокета, переполнение обеих очередей, повтор снимков на модельных часах, перестановка синтетического аудио и выделения памяти. Проверки не добавлены в репозиторий.
- Полный CI, сеанс между двумя ПК, реальный захват рабочего стола, физический ввод, изменение топологии, системный буфер обмена, реальные аудиоустройства и профилирование GPU не выполнялись. Поведение драйверов и частоту сбоев нужно проверять отдельно.
