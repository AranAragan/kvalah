# Rust experimental control components

RUST-02 adds diagnostics and transport on the migration branch. The default entry point remains `electron .`. The experimental launcher starts the existing Kvalah desktop with a separate local diagnostic window. Start from the repository root after a release build. Configure an absolute path to the intended Python interpreter in `KVALAH_DIAGNOSTIC_PYTHON` to enable the two CPU diagnostic operations.

```sh
cargo build --manifest-path rust/Cargo.toml -p kvalah-daemon --locked --release
npx --no-install electron rust/desktop/launcher.cjs --rust-diagnostics
```

The renderer has private methods for state, ping, build, diagnostics, probe, fixed synthetic tokenization and cancellation. Only its top-level frame at the local diagnostic document can invoke them. It receives no filesystem paths, signing keys, model controls or arbitrary Sidecar command API. The daemon uses inherited stdio with a four-byte big-endian length, strict DTOs and a 64 KiB limit. One diagnostic job can be in progress. Health and state use a separate dispatch path. Closing the command pipe cancels the job. Startup and fallback run independently of Python import. The normal Node Compute owner continues to make admission decisions. The Rust diagnostic window labels admission as unevaluated.

The private window does not enroll a device or create a listener. The platform library also provides a native user-only listener for future local consumers. The isolated HTTPS server and replay store are testable control-plane building blocks. Deploying a permanent Coordinator requires durable transactional state. The Rust SecretStore implementation in this stage is limited to synthetic test credentials. Production secrets remain with Electron safeStorage.

## Reproduction

Use Rust 1.100.1 and Node 24.20.0. Install the pinned offload and Electron dependencies with `npm ci --prefix offload --ignore-scripts` and `npm ci`. For the CPU Sidecar matrix install the exact Python dependencies recorded in the native workflow in an isolated Python 3.12 environment. Use absolute executable paths. Append `.exe` on Windows. Native GUI tests on headless Linux use Xvfb.

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
cargo build --workspace --examples --locked --release
cargo build --workspace --locked --release
cargo deny --all-features --locked check
cd ..
node rust/tests/parity/run.mjs integrity
node rust/tests/parity/run.mjs replay rust/target/debug/kvalah-ctl
node rust/tests/parity/run.mjs replay rust/target/release/kvalah-ctl
node rust/crates/kvalah-security/tests/interop.mjs rust/target/release/examples/security_probe
node rust/crates/kvalah-transport/tests/loopback.mjs rust/target/release/examples/transport_lab --bench --output transport.json
node rust/crates/kvalah-python/tests/matrix.mjs rust/target/release/examples/supervise-fixture "$KVALAH_RUST02_PYTHON" supervisor.json --bench
node rust/desktop/tests/ipc.mjs rust/target/release/kvalah-daemon "$KVALAH_RUST02_PYTHON" ipc.json
node node_modules/electron/cli.js rust/desktop/tests/electron.cjs rust/target/release/kvalah-daemon "$KVALAH_RUST02_PYTHON" electron.json
node node_modules/electron/cli.js rust/desktop/tests/fallback.cjs fallback.json
python rust/tests/parity/benchmark.py . rust/target/release/kvalah-ctl b01.json --pairs 5 --iterations 1500
```

For exact sanitizer targets, nightly version, seeds, limits and the three native runner labels, see `.github/workflows/rust01.yml`. Native cross-platform evidence and locally verified private artifact hashes belong in the separate RUST-02 evidence package. Public CI uses ephemeral credentials and the synthetic tokenizer.

