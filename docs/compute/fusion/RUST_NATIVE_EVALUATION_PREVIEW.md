# Native Evaluation preview

Kvalah Source Available License 1.0 applies to this document and the accompanying first-party code.

Launch the packaged desktop with `kvalah.exe --rust-native-preview` on Windows or with `open -a kvalah --args --rust-native-preview` on Apple Silicon. An absolute `--user-data-dir=<directory>` selects a separate Desktop root for a lab run. Both Native launchers use `rust-storage` under the selected root for the Rust profile and `rust-storage-shell` for Electron's singleton. The Windows DPAPI or macOS Keychain credential opens over the existing anonymous parent pipe.

1. Open Compute, enable participation and pair with a compatible Rust Coordinator through its pinned invitation.
2. Under Model evaluation setup, verify the installed Python interpreter, files and official BF16 provenance. For Native MLX import the local conversion manifest and verify its pinned BF16 source and MLX output. Select the dataset context, 256 or 512.
3. Explicitly allow Model evaluation in Permissions, then start participation. Data transfer and Model evaluation have independent consent.
4. On the Coordinator, register the verified variant and the tokenized holdout dataset, then request Evaluation Preflight for this device and the exact evaluation mode. Review the signed cold and warm measurements and approve the calibration. A subsequent assignment carries its approved calibration ID. Use the same runtime, model, context and evaluation mode.
5. Follow Storage, Model evaluation and Result delivery in Compute. The Worker retains an original signed receipt until authenticated Coordinator status settles it. Reopening uses the same identity, exact preflights and pending receipts.

The dedicated Storage launcher is `--rust-storage`. The ordinary launcher continues to use its configured production backend.

## Runtime contracts

Native preferences schema 2 adds an Evaluation consent scope and context. Profiles without that scope default to Storage permissions already recorded for the enrollment. A checked runtime's fingerprint is bound to the configuration at Worker start and compared against fresh Sidecar evidence. Signed Evaluation preflights are bounded to sixteen exact profiles and expire after at most seven days. The Coordinator confirms the approved subset over authenticated HTTPS and attaches the selected calibration to the signed assignment. The Worker independently checks the binding before launching the Evaluation Sidecar.

Storage, delivery and compute run supervised loops. CPU transfers and Native Evaluation can share the enrolled Worker's original profile lock and jointly use one Governor. A FIFO Data slot serializes artifact I/O. Provider execution and model loading acquire the same profile lock exclusively. The optional ownership lanes record includes independent generations while active. It is removed on confirmed release. Durable unknown ownership continues to block another opener.

The Evaluation outbox reserves one publication slot before executing. A bounded preallocated journal preserves the original signed bytes across a failure in the first metadata replacement. After reopen the Worker verifies the saved binding and queries authenticated Coordinator status before delivery. With Evaluation consent the delivery role can settle a retained receipt even if the interpreter or model needs repair. Local receipt retirement follows the Coordinator's terminal status.

The repeatable Windows CUDA and signed synthetic scenarios live under `rust/tests/rust07final` and `rust/tests/rust06`. The physical CUDA scenario reads the installed model and uses an isolated profile and a temporary loopback Coordinator. The accompanying signed Storage memory test changes synthetic telemetry while sending an actual signed HTTPS artifact.
