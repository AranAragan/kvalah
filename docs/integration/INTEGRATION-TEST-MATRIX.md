# MAIN CUTOVER 01 — матрица проверок

Кандидат базового интеграционного прогона `3f070be9e2ca402bd5eec978eab5385cdca9d590`. Исторический merge-коммит `446b84292fcf15f4e819dd9279d1fc75e0973bde` содержит обоих родителей. Результаты рабочих деревьев Node относятся к этому коду. Сборки через Hosted CI привязаны к полному SHA.

| Критерий | Статус | Доказательство |
| --- | --- | --- |
| Синтаксис Node | PASS 169/169 | Локальная проверка npm run check. Отдельно проверен desktop.cjs после i18n-исправления. |
| Node / Electron | PASS 246, SKIP 13, FAIL 0 | Первый полный Windows-прогон 245 PASS, 1 FAIL, 13 SKIP. После локализации диалогов обе Hosted-версии Node 22/24 и повтор Windows прошли. Пропуски относятся к платформенным фикстурам, историческому архиву и отдельным устройствам. |
| Каналы выпуска | PASS 3/3 | Автотесты выделяют старые Electron-теги, вычислительные prerelease, защищённые теги Rust, dispatch и отсутствие замены выпущенных вложений. |
| Compute v2 / Governor / Fusion / Evaluation | PASS 66/66 | Локальный набор с CPU Torch и синтетическими HTTPS Worker. Hosted CPU integration подтвердил те же типы контрактов. Runtime fingerprint и действующая сессия обязательны. |
| AdamW / Frozen A | PASS, FP32 CPU | Локальный Torch fixture. Hosted Apple Silicon выполнил Torch/MLX CPU parity и проверку системного footprint. Ранее сохранённые результаты реальных GPU относятся к своим исходным ревизиям. |
| Electron packaging и updater | PASS | Hosted Linux запустил распакованное приложение в Xvfb. Hosted macOS проверил запуск из распакованного ZIP, обновление установленной тестовой копии и codesign. Живые Latest feeds совпали с файлами v0.9.1. |
| Миграция профиля / блокировка | PASS 12/12 на физическом Mac | Синтетические профили из точного Git-экспорта. Проверены отмена, возобновление, сохранность исходных данных, отказ конкурирующему владельцу и освобождение с дублированным файловым дескриптором. |
| Offload | PASS 189, SKIP 4, FAIL 0 | Унаследованный первый прогон дал 188 PASS, 1 FAIL, 4 SKIP на имени LICENSE-MIT. Тест теперь проверяет точную историческую копию и сохраняет проверки файлов. Реализация Offload сохранена. |
| Rust format check | PASS на изолированной копии ARM64 после исправления | До исправления rustfmt 1.11.0 находил те же 63 расхождения в rust/Cargo.toml и 3 в rust/ui/Cargo.toml, что на исходном RC24. Выполнено штатное форматирование 17 файлов. |
| Rust core и Dioxus suites | PASS | cargo test --workspace --locked для rust/Cargo.toml и rust/ui/Cargo.toml на Windows, macOS и Linux. |
| Строгий Clippy / MSRV | PASS | Оба workspace проверяются Clippy с -D warnings. Отдельно проверяются desktop и UI с Rust 1.89.0. |
| Release build Native | PASS | Release сборки Desktop service и Dioxus GUI выполняются для каждой ОС Hosted матрицы. |
| Физическое GPU-обучение / перенос рабочих профилей | NOT RUN | Испытания этой интеграции выполняются на синтетических профилях, CPU или штатных Hosted runners. |

## Hosted CI

| Проверка | Результат | Протокол |
| --- | --- | --- |
| verify (windows-2025) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156953/job/149694039184) |
| verify (macos-26) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156953/job/149694039529) |
| verify (ubuntu-24.04) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156953/job/149694039532) |
| FP32 PyTorch and MLX parity (macOS ARM64 CPU) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149694039521) |
| Compute CPU integration | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149694039956) |
| Test (Node 24) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149694040005) |
| Test (Node 22) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149694040029) |
| macOS ARM64 packaging and self-update smoke | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149695647654) |
| Packaging smoke build (Linux, unpacked) | PASS | [Журнал задания](https://github.com/AranAragan/kvalah/actions/runs/48699156813/job/149695647661) |

История первой попытки сохранена. [Node/Electron до исправления](https://github.com/AranAragan/kvalah/actions/runs/48697514181) · [Rust до исправления](https://github.com/AranAragan/kvalah/actions/runs/48697514206)

- Node 22 и 24 выявили прямые русские строки в существующих диалогах переноса профиля. Строки перенесены в используемые каталоги. Условия согласия, отмены и выполняемая операция сохранены.
- Hosted Linux получил `MIGRATION_BUSY` вместо контролируемого прерывания при немедленном возобновлении. Синтетическая Unix-проба показала, что копия файлового дескриптора может продлить владение после закрытия исходного. Реализация явно освобождает принадлежащую операции блокировку при выходе. Новый тест сохраняет отказ конкурирующему владельцу. [Семантика flock](https://man7.org/linux/man-pages/man2/flock.2.html)
- Один дополнительный запуск проверки языка в ограниченной песочнице Windows дал EPERM при создании hard link writer marker. Полный прогон в авторизованной изолированной копии прошёл. Механизм writer marker сохранён.

## Отдельная PR-проверка Rust

На ревизии 3f070be workflow Rust native acceptance and parity завершился FAIL. На трёх ОС cargo fmt --all -- --check завершал шаг до Clippy и replay. Задание аудита зависимостей зафиксировало отозванные версии serde, serde_core, serde_derive 1.0.229 в закреплённых lockfile и три advisories для serde_json 1.0.154 в основном workspace. Fuzz и macOS ARM64 CPU RPC прошли. [Первичный журнал полной приёмки](https://github.com/AranAragan/kvalah/actions/runs/48699161839)

Для исправления обновлены записи только четырёх пакетов. Три составляющие serde используют доступную 1.0.228, а serde_json в основном workspace поднят до 1.0.157. Версии и контрольные суммы сверены с crates.io, существующая политика cargo-deny сохранена. [RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649) · [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650) · [RUSTSEC-2026-0659](https://rustsec.org/advisories/RUSTSEC-2026-0659)

После обновления зависимостей аудит прошёл. В Linux основной Cargo workspace дал 250 PASS, 0 FAIL, 1 IGNORE. Исторический Node oracle и Rust ответили побайтно одинаково на 91 случай и в debug, и в release. Итоговый gate остановился из-за единственной синтетической HTTPS-фикстуры, которую обычный Cargo-прогон считает пропущенной, поскольку она требует Node. Hosted job уже устанавливает Node, поэтому полный набор включает эту фикстуру через --include-ignored. Проверка нулевого числа пропусков и критерий 91/91 сохранены. Отдельный адресный запуск той же фикстуры на физическом Mac прошёл за 4,80 с с Node 24.20.0. [Журнал e671bad](https://github.com/AranAragan/kvalah/actions/runs/48703972553/job/149710320060)

На 0eb848b целевой CI Windows, macOS и Linux и оба Node/Electron workflow прошли. В расширенном Rust workflow Linux и macOS получили 251 PASS, а Windows 258 PASS. Все три платформы подтвердили 91/91 побайтных совпадений с Node в debug и release, без пропусков в общем Rust-наборе. Windows также прошёл Native Compute через Desktop HTTP, а этап распределённого CPU RPC остановился с кодом 127. На раннере отсутствовал unzip, хотя контрольные суммы ZIP и модели уже совпали. [Целевой CI](https://github.com/AranAragan/kvalah/actions/runs/48706599129) · [Расширенный Windows workflow](https://github.com/AranAragan/kvalah/actions/runs/48706605209/job/149719257967)

Тот же ZIP проверен и распакован на Windows через установленный Python. Workflow использует этот способ для Windows и сохраняет SHA-256 до распаковки. Лимит всего Windows job увеличен с 60 до 80 минут. Раннер достиг RPC примерно через 58 минут до отдельной холодной сборки и тестов MSRV. Дедлайны отдельных проверок и лимит macOS/Linux сохранены.

Формат обоих Cargo workspace проверен закреплённым Rust 1.100.1 на физическом Mac после исправления. Точные итоги повторной Hosted-приёмки, включая сборки, dependency audit и differential replay, привязаны к текущему SHA в разделе Checks [Draft PR №6](https://github.com/AranAragan/kvalah/pull/6/checks).

## Доступность компонентов

| Компонент | Состояние и проверка | Доступность |
| --- | --- | --- |
| Rust Workspace GUI | Dioxus, тесты workspace и release build | macOS ARM64 v0.10.0 доступен по закреплённому тегу. Интеграционная сборка служит проверке. |
| Native Service | Hyper/Tokio, Rust workspace, synthetic profile tests и Windows profile bridge | Используется Rust Workspace в рамках выбранного профиля. |
| Native Agent | Регрессии runtime, scopes, undo, cancellation и проверяемой публикации результата | Работает через интерфейс Agent при доступном провайдере. |
| Chat и локальные модели | Native тесты, Node tests, provider contracts и smoke электронного GUI | Выбор движка и модели в Settings. Для генерации предполагается настроенный провайдер. |
| Native Storage / Coordinator / Worker | Workspace tests, очередь, fencing, TLS и Node profile bridge | Поддерживаемые роли через явное согласие и admission. |
| Fusion / CUDA / MLX | Существующие Node и Python модули, CPU reference, Torch/MLX CPU parity и проверки GPU UUID | Полный исторический workflow остаётся в совместимой оболочке. Физические GPU-прогоны имеют собственную приёмку. |
| Node Compute и Electron | Полный Node suite, синтетический HTTPS, Linux render smoke, macOS packaging/update | Существующая линия установки и обновлений. |
| Offload | Сохранённый Node MCP/runtime, полный пакетный тест | Пакет и прежние сценарии Node/Electron остаются доступны. |
| Выпуск и обновления | Автотесты guard, настройки workflow и живые manifests | Два канала описаны в [DUAL-RELEASE-CHANNELS.md](DUAL-RELEASE-CHANNELS.md). |

Подтверждения веток и опубликованных файлов собраны в [RELEASE-INTEGRITY.md](RELEASE-INTEGRITY.md).
