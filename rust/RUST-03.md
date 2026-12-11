# Rust Storage laboratory integration

The library preserves the Coordinator and Fusion SQLite layout and the existing worker and peer stores. The SQL in `crates/kvalah-storage/schema` follows the pinned Node oracle `6bf57cad12c1d6c706d7967d25963472eb0afad6`. Node constructors and actual dev.7 DDL are used in the differential suite.

The writer serves explicitly initialized laboratory profiles. Use the actor's bounded transactions for mutations and read operations. Separate applications can open verified snapshots with read-only SQLite while the writer retains exclusive access to its live files. A legacy Node executable receives the live directory only through the laboratory launcher, which applies and checks the writer selection and opens its SQLite files in exclusive mode. A switched writer releases the databases before releasing the process lock.

Replay claims use the original `nonces` table. The expiry index and three triggers keep the monotonic clock floor and live count durable through the original Node INSERT and DELETE path. No SQLite user-version change is needed. Older clients map rejected nonce inserts to their original REPLAY response.

For backups, the storage actor serializes the entire snapshot against its other operations. SQLite Online Backup includes the WAL, and the manifest binds the logical rows and managed artifact bytes. Restore builds a new laboratory profile. Backend rollback checks the latest watermark and hands the current files to Node. It does not copy over newer committed work. On Unix the directory is synchronized after atomic publication. On Windows the file is flushed before publication, and the verified recovery model covers process termination. Physical power loss is outside that model.

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --release -p kvalah-storage --features fault-injection --example storage_probe
cargo deny --locked --all-features check
cd ..
node --disable-warning=ExperimentalWarning rust/tests/rust03/matrix.mjs rust/target/release/examples/storage_probe storage.json
node --disable-warning=ExperimentalWarning rust/tests/rust03/bench.mjs rust/target/release/examples/storage_probe storage-bench.json
```

Use the same profile template and hardware for both benchmark processes. Append `.exe` on Windows. The large stream examples require the explicit `--large` measurement mode and enough scratch space. The process-fault harness kills only the child it launched after the child confirms the requested boundary.
