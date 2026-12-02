# RUST-01 — журнал

- 2026-12-01. Ветка feature/rust-backend-migration и отдельный worktree от 6bf57cad12c1d6c706d7967d25963472eb0afad6. Git tree ce65870b3d735241bd2ef9b6e5e643fa17ec0221. В инвентаре RUST-00 указан объект аннотированного тега dev.8 761efc113bf1894af6eb4db4a1bd6d177cc9681f. Peeled commit — ea2ce937aa78dcca656b8583d4210f1c9255a605.
- Границы RUST-01. Core, Protocol, CLI и тестирование в отдельном Rust workspace. Node dev.8-hotfix.1 и Python Sidecar 0.4.0 работают как oracle. Живой кластер и SQLite не используются как стенд.
- Stable toolchain зафиксирован на Rust 1.100.1. Выпуск исходного рабочего профиля, GPU training, TLS/secret bridge и переключение ролей выходят за рамки этого этапа.
- Core, Protocol, CLI и differential runner реализованы. Сверены 56 reason codes с HTTP mapping. Все 91 синтетических сценария имеют точное совпадение на Windows x64 MSVC и нативном Linux x64 GNU под Ubuntu WSL2.
- Архивный паритет подтверждён для Language Expert v2 и MLX-STABILITY-01 v6. Совпали исходные байты, повторная запись и Frozen A. Девять исторических подписей прошли Node и Rust. Хеши семи архивов совпали с RUST-00.
- Первый RustSec прогон выявил RUSTSEC-2026-0620. `ed25519-dalek` обновлён до 3.0.0 и `curve25519-dalek` до 5.1.0. Повторный аудит прошёл без ошибок. Для двух версий `syn` остался один warning.
- Windows и Ubuntu WSL2 подтвердили locked debug/release, форматирование, Clippy и тесты. Linux harness с AddressSanitizer выполнил по 10 000 прогонов для JSON, Safetensors и wire/signature. На Windows дополнительно проверен `cargo-nextest`.
- Исходная локальная приёмка дала 16/17 критериев. Её архив хранится в `release/rust-migration/RUST-01/` основного workspace.
- 2026-12-01. RUST-01 — PASS, 17/17 критериев. Windows x64 MSVC, Linux x64 GNU и нативный macOS ARM64 подтвердили кандидат `76599d18ae4961f756ec72a06d94ed9ebf9eb95a`, tree `4adf94c2b302abc86e74e9108291e34ab2697618`. На всех платформах прошли 16 Rust-тестов и по 91 точному совпадению в debug и release. [GitHub Actions run 46709609030](https://github.com/AranAragan/kvalah/actions/runs/46709609030)
- GitHub `macos-26` подтвердил `uname -m = arm64`, host `aarch64-apple-darwin`, Node `process.arch = arm64` и архитектуру обоих Mach-O. Зафиксированы Rust 1.100.1, Node.js 24.20.0 и SHA-256 `Cargo.lock` `24a7e49a95e6d306d4c1828fd661915d06e818205080427bbdb581a22bdc3002`.
- MSRV 1.89.0 подтверждён сборкой на Windows x64 и macOS ARM64. На Windows на этой версии также прошли 16/16 тестов. Исторический M01 имеет статус SKIP из-за отсутствия `experiment-v01.zip`.
- Итоговый архив, машинные результаты B01 на ARM64, контрольные суммы и план RUST-02 находятся в `release/rust-migration/RUST-01-FINAL/` основного workspace. Исходники RUST-02 ожидают отдельного этапа после анализа отчёта.

## RUST-02

- Исходный HEAD 81930aaf содержит только журнал RUST-01 поверх принятого 76599d18. До начала реализации зафиксированы 30 критериев и лимиты B01/B05/B06 в rust/tests/rust02/criteria.json.
- Security и граница SecretStore. Подтверждены четыре комбинации подписи Node/Rust и девять исторических подписей. Зафиксирован STRICT-BASE64-01.
- Transport и reconnect. На Windows прошли четыре комбинации HTTPS, pin, причины отказа, восстановление изолированного сервера и потеря ACK. Измерены отдельные control/data соединения под нагрузкой.
- Platform, Python и Runtime Identity. На Windows проверены владение процессами, отмена, UTF-8, сверка runtime fingerprint и реальные операции Sidecar 0.4.0 с синтетическим токенизатором. После неожиданного SIGKILL самого Unix daemon поведение отличается от штатного закрытия pipe.
- Electron. Экспериментальный launcher и отдельное окно подтвердили чтение состояния при медленном probe, отмену и проверку отправителя. При обычном запуске используется существующий Node backend.
- Итоговые статусы нативной матрицы, performance gates и контрольные суммы сохраняются в отдельном пакете RUST-02. Переход к RUST-03 требует анализа этих результатов.

## RUST-03

- Начальная ревизия `51f3f62` проверена по архиву RUST-02. 28 критериев и 17 точек отказа зафиксированы в `rust/tests/rust03/criteria.json` до реализации.
- `kvalah-storage` открывает четыре изолированных хранилища, применяет SQL исходных миграций, сохраняет ленивое создание Fusion и фиксирует журнал версий. Основная очередь пишет на отдельном потоке.
- SQLite сохраняет глобальную уникальность nonce и границу часов при возврате к Node. Артефакты публикуются после проверки и синхронизации. Экспериментальный перенос writer использует поколение профиля и эксклюзивный доступ SQLite.
- Нативные доказательства, исторические контрольные суммы и репетиция переключения хранятся в отдельном пакете RUST-03.
- 2026-12-02. RUST-03 — PASS, 28/28 на `3397ff0c58dfa65cf475ef82dd51751babaeebea`. Windows x64, Linux x64 и macOS ARM64 подтвердили схему, восстановление и совместимость с Node. Архив RUST-03-FINAL прошёл отдельную сверку 199 файлов. SHA-256 архива `5c873678b582a33354913fb16930015194fad8f0d3771d1db89916a7db2058ff`. [Нативный CI](https://github.com/AranAragan/kvalah/actions/runs/46760867988)

## RUST-04

- 2026-12-02. Старт после независимой проверки RUST-03. Зафиксированы 35 групп приёмки и пределы B04/B05 в `rust/tests/rust04/criteria.json`. SHA-256 `f68052ff17f095619737b5d62ca89289d570b792486db95fbd53384736e0e237`.
- Лабораторные crate Coordinator, Scheduler и Governor используют SQLite и CAS RUST-03. Node Worker совместим с обычной и чанковой передачей. Проверены повторные запросы, потеря ACK, таймаут lease и восстановление частичной загрузки после остановки процесса.
- Тестовый исполнитель проверяет переходы раунда и продвижение Train cursor. Математика агрегации, специализированные Fusion-маршруты и вычислительные модули остаются в существующих компонентах. Нативные испытания и замеры записываются отдельно от реализации.

## RUST-05

- Проверены принятый RUST-04 `cc17fae249171eb9242d8034e9f9f2b3afb3fe4b`, Cargo.lock и общий архив RUST-03/04. Сверка вложенных манифестов подтвердила 199 файлов RUST-03 и 194 файла RUST-04. [Нативный CI RUST-04](https://github.com/AranAragan/kvalah/actions/runs/46778412289)
- До реализации закреплены 24 условия приёмки в `rust/tests/rust05/criteria.json`. SHA-256 `4389dbea178a9a57ea4b20be53b35da22451d992bbd17cfd9cf99d2b3075a965`. Переход к управляющему слою Expert Fusion зависит от приёмки Worker.
