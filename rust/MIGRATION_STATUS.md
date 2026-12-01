# RUST-01 — журнал

- 2026-12-01. Ветка feature/rust-backend-migration и отдельный worktree от 6bf57cad12c1d6c706d7967d25963472eb0afad6. Git tree ce65870b3d735241bd2ef9b6e5e643fa17ec0221. В инвентаре RUST-00 указан объект аннотированного тега dev.8 761efc113bf1894af6eb4db4a1bd6d177cc9681f. Peeled commit — ea2ce937aa78dcca656b8583d4210f1c9255a605.
- Границы RUST-01. Core, Protocol, CLI и тестирование в отдельном Rust workspace. Node dev.8-hotfix.1 и Python Sidecar 0.4.0 работают как oracle. Живой кластер и SQLite не используются как стенд.
- Stable toolchain зафиксирован на Rust 1.100.1. Выпуск исходного рабочего профиля, GPU training, TLS/secret bridge и переключение ролей выходят за рамки этого этапа.
- Core, Protocol, CLI и differential runner реализованы. Сверены 56 reason codes с HTTP mapping. Все 91 синтетических сценария имеют точное совпадение на Windows x64 MSVC и нативном Linux x64 GNU под Ubuntu WSL2.
- Архивный паритет подтверждён для Language Expert v2 и MLX-STABILITY-01 v6. Совпали исходные байты, повторная запись и Frozen A. Девять исторических подписей прошли Node и Rust. Хеши семи архивов совпали с RUST-00.
- Первый RustSec прогон выявил RUSTSEC-2026-0620. `ed25519-dalek` обновлён до 3.0.0 и `curve25519-dalek` до 5.1.0. Повторный аудит прошёл без ошибок. Для двух версий `syn` остался один warning.
- Windows и Ubuntu WSL2 подтвердили locked debug/release, форматирование, Clippy и тесты. Linux harness с AddressSanitizer выполнил по 10 000 прогонов для JSON, Safetensors и wire/signature. На Windows дополнительно проверен `cargo-nextest`.
- RUST-01 остаётся BLOCKED по нативному macOS ARM64. Матрица CI подготовлена. Подробные результаты, B01 и ZIP доказательств находятся в `release/rust-migration/RUST-01/` основного workspace. Команды повторного запуска приведены в `rust/README.md`.
