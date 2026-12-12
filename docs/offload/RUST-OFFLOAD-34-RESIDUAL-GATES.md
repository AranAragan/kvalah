# Residual acceptance gates

| Gate | Evidence and remaining work |
| --- | --- |
| Windows HTTP | UNRESOLVED. Historical attempt one crossed the 15 s deadline in a fan-out fixture. Attempt two passed. The old receipts lack admission, queue, connect, acknowledgment and release spans. New per-call arrival, finish and client elapsed measurements cannot retroactively apportion the original stall. No deadline changed. |
| Model reliability | The first Mac holdout passed in strict mode. The unguarded draft failed. Very small models are not certified for free-form interpretation. Require the exact threshold per device, model, backend, corpus and strategy. |
| Independent OS identity | Linux's existing separate-principal test is retained. An invalid workspace token or an unrelated same-user connection never counts as a second OS principal. No new accounts, TCC changes, or account elevation. |
| Physical ownership | Require actual resident buffers, real generation, a competing submit, fencing on crash, quiescence and later release. The simulated scheduling tests and the local hash load are separate. |
| Training and Fusion | NOT RUN on isolated hardware profiles without their own validated training configuration. Windows preflight requires a verified runtime UUID and compatible CUDA NF4 model. Apple preflight requires an official profile, verified Native MLX runtime and compatible MLX 4-bit variant. GGUF inference weights cannot fill those roles. Never use a live user profile, a synthetic lease or a spoofed sampler to supply missing evidence. |
| Cross-host | No authenticated distributed Offload contract. See the [boundary analysis](RUST-OFFLOAD-34-DISTRIBUTED-BENCHMARK.md). |

The Rust draft cache is local, opt-in and memory-only. The entry key binds the workspace, task including mode and source identity, provider catalog digest, tokenizer capability, context, output budget and schema version. Recheck model identity before insertion. No catalog digest means no draft cache. The existing TTL, LRU and bounded eviction rules remain. Never reuse results as cross-device proofs.

For comparison use the same 63 TypeScript files and 127 dependency edges. On MSI at `82e83af`, eight warm pairs and three fresh-process pairs gave release median 344.762 ms uncached and 23.613 ms cached versus 37.725 ms in the Node oracle. The corresponding debug medians were 1198.028, 172.677 and 37.595 ms. Debug data are not comparable with the release baseline. The other fourteen files in the original 77-file set are still outside the matched subset. No SecretFilter policy change was made.
