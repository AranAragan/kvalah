# MAIN CUTOVER 01 — итог

**READY_FOR_MAIN_MERGE_APPROVAL** · [Draft PR №6](https://github.com/AranAragan/kvalah/pull/6)

| Опорная ревизия | SHA |
| --- | --- |
| main до объединения | `7f76c2500f83f09894b0d6ee8249398d352f718a` |
| Rust Workspace и опубликованный v0.10.0 | `75c391fc7863e7a18d19ade2aeca9edfd0f277ab` |
| Общий предок | `782d838fb852c24a0fb5d207c9bc269455014790` |
| Merge-коммит | `446b84292fcf15f4e819dd9279d1fc75e0973bde` |
| Кандидат кода после исправлений CI | `3f070be9e2ca402bd5eec978eab5385cdca9d590` |

Обе проверки `git merge-base --is-ancestor` прошли. Merge-коммит имеет два указанных родителя. Сохранены 214 коммитов Rust и шесть уникальных коммитов main. Разобраны 37 конфликтующих файлов. Сохранены архивные команды Fusion, Validation, измерение памяти, временное восстановление lease и материалы P0. [Матрица конфликтов](MAIN-MERGE-CONFLICTS.md)

## Проверки продукта

Hosted CI для кода `3f070be` прошёл на Windows, macOS и Linux. Проверены оба Cargo workspace, Clippy, MSRV 1.89.0 и выпускные сборки Native Desktop и Dioxus. В CI проверены SBOM и notices для обеих платформ распространения. [Rust CI](https://github.com/AranAragan/kvalah/actions/runs/48699156953)

Node 22 и 24, Compute CPU, Torch/MLX parity на CPU, Linux Electron smoke и обновление macOS Electron прошли. Локально прошли 66 адресных Compute/Fusion регрессий и 12 тестов синтетического переноса профилей на физическом Mac. [Node/Electron CI](https://github.com/AranAragan/kvalah/actions/runs/48699156813)

Существующая Electron-версия прошла проверки запуска и обновления на Hosted Linux/macOS. Канал Electron использует Latest `v0.9.1`. Проверка реальных URL `latest.yml`, `latest-mac.yml` и `latest-linux.yml` показала побайтовое совпадение с закреплёнными файлами `v0.9.1` и совпадение имён установщиков с активами старого релиза. [Каналы выпуска](DUAL-RELEASE-CHANNELS.md)

Реальное GPU-обучение и перенос рабочих регистраций в рамках этой интеграции имеют статус NOT RUN. Унаследованные 63 и 3 расхождения форматирования зафиксированы отдельно. Полная таблица результатов, первичных сбоев и ограничений находится в [матрице тестов](INTEGRATION-TEST-MATRIX.md).

## Выпуск и лицензии

Опубликованный GitHub Release ID `477561233`, время публикации, тег и три файла совпали до объединения и после создания PR. SHA-256 `Kvalah-0.10.0-mac-arm64.zip` равен `988c7cbe13236c324db358f3ae4b0b63627f26519766e2741501fe1fc38d5ef8`. [Релиз macOS ARM64](https://github.com/AranAragan/kvalah/releases/tag/v0.10.0) · [Сверка файлов](RELEASE-INTEGRITY.md)

`LICENSE-MIT` совпадает со старым MIT-текстом main. Текущие Source Available копии и notices сохранены. Исторические версии продолжают действовать по условиям соответствующих ревизий. Публичный допуск macOS ARM64 относится к точному SHA уже выпущенного архива. [Лицензирование](../LICENSING.md)

## Следующий этап

Полный графический процесс Fusion, часть управления устройствами и MCP Offload остаются в совместимых Node/Electron путях. Существующие регистрации и рабочие данные остаются у своего владельца. [Границы дальнейшей миграции](NEXT-RUST-MIGRATION.md)

Draft PR предназначен для проверки владельцем. Следующее решение — разрешение на историческое слияние в main с сохранением обоих родителей и отдельного опубликованного тега.
