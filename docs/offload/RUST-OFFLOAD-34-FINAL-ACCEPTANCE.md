# PR #11 acceptance ledger

**PR11_PARTIAL_WITH_EVIDENCE**. This branch is a draft. It does not authorize merge, release, or production cutover. The final per-host receipts, measured series, CI attempts and candidate SHA belong to the separate evidence manifest and the [draft PR](https://github.com/AranAragan/kvalah/pull/11). The source checkpoints below retain their own outcomes.

| Checkpoint | Reproducible change |
| --- | --- |
| f2bfc5b | Original artifact and 30-case independent judge |
| b4a1cbb | [Historical case-by-case audit](RUST-OFFLOAD-03-QUALITY-RECOVERY.md) |
| 1e34b95 | Separate corpus frozen before implementation |
| 4c754b5 | Optional scoped record modes, typed handoff, exact routing |
| 4cc8ee7 | Physical comparison and SDK timing |
| 938723b | Explicit GPU identity and real recovery probes |
| 82e83af | Directed reference values and row-level hashes |
| a776d96 | Multilingual field labels and bounded negative proof |
| b975515 | Multipart weights, device checks and ownership before model loading |

### What callers can rely on

The default remains `draft`. For deterministic queries use the existing search, outline, symbols, textual references, dependencies, stats, hash and todo tools. Workspace-wide automatic operations must not broaden a caller's path restriction. Code queries use the existing native analysis and cache, not a model's invented syntax graph.

For a record lookup, supply an exact identifier and an explicit `grounding` mode to `kvalah_delegate` or `kvalah_auto`. The admitted files go through workspace checks and filtering. `extract` scans without model calls. `evidence` lets the model choose an ID and makes a checked literal citation, without asserting semantic verification. `safe` additionally requires matching entity, field and applicable state. The answer is the literal source record, never a free-form extrapolation. Retrieval ranks bounded source ranges. Map-Reduce passes only selected IDs to the reducer. Incomplete history, competing values and unsupported intent can produce `LOCAL_DELEGATION_UNVERIFIED` with a reason, scope and return to the primary agent. A complete negative search is bounded to normalized fields on the supplied exact-identifier records.

A match proves what a record states, not that it is true in the world. Handoffs, errors and missing tasks earn zero credit. No automatic cloud dispatch is introduced.

### Evidence

- [Protocol and paired results](RUST-OFFLOAD-34-MODEL-COMPARISON.md)
- [Physical identities, GPU execution and ownership](RUST-OFFLOAD-34-MULTI-DEVICE-ACCEPTANCE.md)
- [Coordinator and Worker boundary](RUST-OFFLOAD-34-DISTRIBUTED-BENCHMARK.md)
- [Open gates, timing and cache](RUST-OFFLOAD-34-RESIDUAL-GATES.md)

The historical ZIP is immutable. At the intermediate release guard, 19 asset IDs, sizes and published hashes matched. Seven independent downloads included the three updater manifests, both checksum manifests and the macOS ARM64 ZIP. The release tag still points to `75c391fc7863e7a18d19ade2aeca9edfd0f277ab`. The ZIP SHA-256 is `988c7cbe13236c324db358f3ae4b0b63627f26519766e2741501fe1fc38d5ef8`. Electron Latest is `v0.9.1`.
