# Kvalah RUST-01

Этот workspace содержит чистое ядро, кодеки протоколов и консольный стенд для сравнения с Node. Эталонный commit `6bf57cad12c1d6c706d7967d25963472eb0afad6` и tree `ce65870b3d735241bd2ef9b6e5e643fa17ec0221` соответствуют сборке `0.10.0-fusion.1.dev.8-hotfix.1` с Python Sidecar `0.4.0`.

`kvalah-core` предоставляет базовые идентификаторы, проверяемые целые, ошибки и интерфейсы времени. `kvalah-protocol` содержит canonical JSON, SHA-256, KC2, проверку Ed25519, wire DTO и потоковый FP32 Safetensors. `kvalah-ctl` запускает проверки и B01 в отдельном процессе.

## Сборка и сравнение

Команды выполняются из корня изолированной ветки. Для Windows нужен MSVC x64 developer shell. Для матрицы используйте Node.js 24.20.0, Git, Rustup и локальный компилятор целевой платформы. Checkout должен сохранять байты каталога Git, включая окончания строк. В новом clone задайте `core.autocrlf=false` до checkout. `rust-toolchain.toml` выбирает Rust 1.100.1 и компоненты `rustfmt` и `clippy`.

```text
npm ci --prefix offload --ignore-scripts
cd rust
rustc -vV
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
cargo build --workspace --release --locked
cd ..
node --test rust/tests/parity/compare.test.mjs
node rust/tests/parity/run.mjs integrity
node rust/tests/parity/run.mjs replay
```

Дополнительный прогон `cargo nextest run --workspace --locked` подтверждён на Windows с `cargo-nextest 0.9.152`. Установщик опубликован в [официальном релизе nextest](https://github.com/nextest-rs/nextest/releases/tag/cargo-nextest-0.9.152).

`run.mjs replay` выбирает release-бинарник текущей платформы. Для проверки debug передайте `rust/target/debug/kvalah-ctl.exe` на Windows или `rust/target/debug/kvalah-ctl` на macOS и Linux. `replay [binary] [output]` загружает эталон и кандидат. `oracle [root] [output]` и `candidate [binary] [output]` позволяют снять наблюдения по отдельности. `offline [observations] [output]` сверяет готовый вывод кандидата с зафиксированным golden. `integrity [root]` сверяет хеш набора и Git blobs Node oracle.

Чтобы обновить синтетический набор после согласованного изменения контракта, сначала изолируйте точный commit oracle, установите его Offload зависимости и запустите `node rust/tests/parity/fixtures.mjs <oracle-root> generate`. Команда формирует ожидания через Node oracle. Код Rust можно запускать независимо после записи golden.

## Архивный паритет и B01

Из корня ветки на Windows подставьте в `$ArchiveRoot` путь к исходным девяти документам RUST-00 и семи архивам. Python 3.12 открывает архивы локально. Отчёт записывает хеши и исходы проверок, а временные файлы находятся в системном временном каталоге.

```powershell
$Oracle = (Get-Location).Path
$ArchiveRoot = (Resolve-Path -LiteralPath (Read-Host 'Путь к workspace с архивами RUST-00')).Path
$Evidence = Join-Path $ArchiveRoot 'release/rust-migration/RUST-01'
$Ctl = Join-Path $Oracle 'rust/target/release/kvalah-ctl.exe'
python rust/tests/parity/history.py $ArchiveRoot $Oracle $Ctl "$Evidence/history-results.json"
python rust/tests/parity/benchmark.py $Oracle $Ctl "$Evidence/benchmark-results.json" --pairs 5 --iterations 1500
```

Для Linux и macOS используйте те же аргументы `history.py` и `benchmark.py` с `python3` и нативным `rust/target/release/kvalah-ctl`. Пары B01 запускаются последовательно, порядок внутри каждой второй пары меняется. Peak working set измеряется на Windows. На POSIX скрипт получает `ru_maxrss` и CPU time дочернего процесса через `wait4`.

## Fuzzing и зависимости

Fuzz workspace использует `Cargo.lock` основной сборки. Сначала создайте корпус из синтетических fixtures, затем запускайте каждый parser target на нативном Linux x64 с C++ toolchain.

```bash
cd rust
node tests/parity/fuzz-corpus.mjs fuzz/corpus
rustup toolchain install nightly-2026-12-01 --profile minimal
cargo install cargo-fuzz --version 0.13.2 --locked
for target in json tensors wire; do
  cargo +nightly-2026-12-01 fuzz run "$target" --features fuzzing -- \
    -seed=2401 -runs=10000 -max_len=8192 -rss_limit_mb=512
done
git diff --exit-code -- Cargo.lock
```

```text
cargo install cargo-deny --version 0.22.2 --locked
cargo deny --locked --format json check
cargo metadata --locked --format-version 1
cargo tree --locked --target all -e features
cargo tree --locked --target all -d
```

`cargo-deny` покрывает RustSec, лицензии, источники и дубли версий. SBOM и инвентарь features связываются с SHA-256 `Cargo.lock`. `tests/parity/dependencies.py` принимает файлы Cargo из `.work` каталога доказательств, путь к `CARGO_HOME` и проверенный commit базы RustSec.

Матрица находится в `.github/workflows/rust01.yml`. Измерения, границы контрактов и статус приёмки находятся в `release/rust-migration/RUST-01/` основного workspace.
