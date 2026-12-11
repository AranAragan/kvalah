# RUST-OFFLOAD-01 — итоговый отчёт

**RUST_OFFLOAD_L1_PASS.** Native MCP физически проверен на MSI Windows x64 и MacBook M1 Pro ARM64. Отдельный CI проверил тот же исходный код на Windows x64, macOS ARM64 и Ubuntu x86_64. [Hosted CI](https://github.com/AranAragan/kvalah/actions/runs/48741171034)

- База `2cb5f0607547f4da5b47dffdd1ea3c984d1cf9cc`.
- Проверенный исходный коммит `e09ad6ae9f01aecc179c9ad11fa7868c93bd10e8` в `feature/rust-offload-mcp-01`. Позднейшие правки отчётов не меняют проверенные исходники.
- Открыт [Draft PR №7](https://github.com/AranAragan/kvalah/pull/7).

## Возможности и приёмка

Сервер предоставляет `kvalah_status` и `kvalah_compute`. Доступные операции — `search`, `hash`, `stats`, `todo`. Переиспользуемая библиотека `kvalah-offload` читает разрешённые файлы внутри открытого workspace. Отдельный stdio-сервер контролирует входные кадры, очередь, дедлайн и отмену. [Архитектура](RUST-OFFLOAD-01-ARCHITECTURE.md)

| Требование | Статус | Доказательство |
| --- | --- | --- |
| Запуск без Node в PATH сервера | PASS | Пустой PATH, исполняемый файл по абсолютному пути на пяти стендах. |
| Инициализация клиента и обнаружение | PASS | MCP SDK 1.32.2, handshake 2025-11-25, два инструмента, объявлены четыре операции, `readOnlyHint`. |
| Операции и паритет с Node | PASS | 13 одинаковых результатов на Windows и 12 на macOS/Linux. Дополнительный случай Windows проверяет обратные слеши. Сравниваются JSON, Unicode, порядок результатов, digest и режимы выдачи. |
| Ограничение workspace | PASS | 14 отказов на Windows и 11 на macOS/Linux. Проверены traversal, абсолютные и скрытые пути, junction/symlink, hard link, блокировка секретов, лимиты файлов и сохранность содержимого вне корня. Отдельные два отказа на каждом стенде покрывают ссылку или junction в качестве самого корня с разделителем и без него. |
| Отмена | PASS | Ответ отменённого активного и ожидающего запроса подавлен. Следующий запрос принят. Сравнение с Node сохранено в квитанции. |
| Завершение stdio | PASS | Выход при EOF с запросом в работе и при разрыве stdout. В физическом прогоне с незавершённым запросом выход занял 14,95 мс на Windows и 50,81 мс на MacBook. |
| Одновременные запросы | PASS | Шесть одновременных запросов, ответы сопоставлены по ID. Под нагрузкой возвращается `BUSY`, ожидающий запрос можно отменить. Превышение дедлайна выдаёт структурированную ошибку. |
| Большие каталоги и файлы | PASS | Корпус из 6 000 файлов и отказ при файле в 50 000 001 байт. На обоих физических стендах Rust и Node также одинаково обработали разрешённый файл в 48 000 000 байт и совпали с независимым SHA-256. Превышение размера JSON-кадра и некорректный JSON проверены отдельно. |
| Проверка ресурсов | PASS | После 96 запросов на физических стендах число дескрипторов и потоков осталось 53/6 на MSI и 4/3 на MacBook. У MCP нет дочерних процессов в этой серии. RSS до/после составил 7 012 352/6 762 496 и 5 980 160/6 012 928 байт соответственно. |
| Сборка и статические проверки | PASS | Release, unit-тесты, форматирование и Clippy с `-D warnings` на трёх ОС. На Linux дополнительно пройдена сборочная проверка MSRV 1.89.0 с `--locked`. |

На Mac запуск выполнен из отдельного worktree. Отпечатки HEAD, статуса, staged и unstaged diff исходной лабораторной копии до и после совпали. Linux проверен на GitHub Actions.

## Штатные возможности вне L1

AST, symbols, references, dependency graph, делегирование LLM, map-reduce, общий IPC Compute, кэш и действующая работа Electron остаются в Node Offload v0.4. GPU-операции сохраняют текущее владение ресурсами. Интеграция с Dioxus и Coordinator/Worker относится к следующим этапам. Границы и критерии RUST-NEXT-02…05 описаны в архитектуре. [План переноса](RUST-OFFLOAD-01-ARCHITECTURE.md#следующие-этапы)

Поддержка JavaScript look-around и обратных ссылок остаётся у Node. Rust применяет собственные ограничения путей, Unicode, файлов с секретами и ошибок протокола. Они проверены отдельно от случаев полного совпадения. [Таблица совместимости](RUST-OFFLOAD-01-PARITY.md#различия)

## Доказательства

Артефакты CI содержат бинарник, SHA исходников и синтетические квитанции. [Windows x64](https://github.com/AranAragan/kvalah/actions/runs/48741171034/artifacts/16498433595), [macOS ARM64](https://github.com/AranAragan/kvalah/actions/runs/48741171034/artifacts/16498428457), [Ubuntu x86_64](https://github.com/AranAragan/kvalah/actions/runs/48741171034/artifacts/16498004874).

| Стенд | SHA-256 проверенного нативного бинарника |
| --- | --- |
| MSI Windows x64, физический | `b79f68f736deef00611ac2cb3e76938e410078a7467833a87f8bf0142c2d3602` |
| MacBook M1 Pro ARM64, физический | `1eac74296cb410d964dd2e518b467b77ef8f9ef7c935e5e0425c22ca31d9eef9` |
| [Windows x64, Hosted](https://github.com/AranAragan/kvalah/actions/runs/48741171034/job/149833512417) | `da059639e8e9f28bba5d3c53787a97b8877e5f61808c299820301ac331ded259` |
| [macOS ARM64, Hosted](https://github.com/AranAragan/kvalah/actions/runs/48741171034/job/149833512387) | `0588780594d0ae650f59a4098954ed60b3879f5d46d7a5363f2557961bce09b3` |
| [Ubuntu 24.04 x86_64, Hosted](https://github.com/AranAragan/kvalah/actions/runs/48741171034/job/149833512024) | `51549af79f786c10e2618a647c56f3701a8ab130a149c0415cb32cdbfab11ebb` |

| Локальная квитанция | SHA-256 |
| --- | --- |
| `windows-verification.json` | `d0a3eadfc23403086fb6faeb7db3a65deefb925081c4d4fc5304955f772ccf3b` |
| `windows-benchmark.json` | `6259b852f0a7ac09c34233ff9c2c57a769e9719bf94e62e93e345eb9bab2d21b` |
| `windows-sdk-smoke.json` | `dd6b6b8e3fc6596f408221c152ae6514bb227b371efcca991d9b01c34dc3bb51` |
| `windows-large-file.json` | `24e0acde4238508013d6234ebffdb6fe8d9cbdaf00fbd4d3ae060a76182ed14b` |
| `macbook-verification.json` | `db90cd0839cd60a0a2b16d1ccc2f08a9342177eda1972dd5f5f0fccf4c795f12` |
| `macbook-benchmark.json` | `ff3a407dded0e5cf8743baaeccf6871f4f30a9d59c79ba058d9feeabc351efef` |
| `macbook-sdk-smoke.json` | `dd6b6b8e3fc6596f408221c152ae6514bb227b371efcca991d9b01c34dc3bb51` |
| `macbook-large-file.json` | `998fa3eacc5ba183c5daf04d2cd136c39651b81f91ba5d5f3f8f8b76afe4d4b1` |

SHA-256 синтетического файла на 48 МБ — `9ef7c0ea8a7c2ab82396a3b4d977ab8c897dc3a66d37183d7004f94cfc2e0845`. Обе физические сборки вернули эту сумму, независимо вычисленную клиентом.

Для воспроизведения тестов после сборки запустить `node rust/tests/offload/sdk-smoke.mjs <binary>` и `python -X utf8 -B rust/tests/offload/verify.py --binary <binary> --source-sha e09ad6ae9f01aecc179c9ad11fa7868c93bd10e8 --output verification.json`. Прогон создаёт временный синтетический workspace. [Сравнительные измерения](RUST-OFFLOAD-01-BENCHMARK.md)

Публичный `main` остался на указанной базе. Сверены Git-тег `v0.10.0`, метаданные его опубликованных файлов и Electron Latest `v0.9.1`. Изменения L1 доступны для ревью. [Draft PR №7](https://github.com/AranAragan/kvalah/pull/7)
