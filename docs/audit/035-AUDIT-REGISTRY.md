# 03.6 stabilization register

The audit used 4c492a18c6ed41e2d15e1ffa83994586349c9e10. Source ranges and current in this register refer to the frozen input c528ec993bdaa84c079f695b3b492c4de3cc23d8. Candidate results and binaries are bound separately after commit. Previous IDs are cross-references only. The owner supplement and recovery case are distinct from the 21 auditor findings. Pending means the finding still needs review. It is never counted as fixed.

| ID | Severity | Surface | Frozen location | Assessment | Risk / next verification |
|---|---|---|---|---|---|
| K-01 | High | Local interactive consent | rust/apps/kvalah-desktop/src/http/compute/preparation.rs:469-483 | BLOCKED | Pending targeted review / Active vs background, revocation, limits |
| K-02 | Medium | Budget settlement | rust/apps/kvalah-desktop/src/http/offload.rs:491-505 | BLOCKED | Pending targeted review / Failure, cancellation, restart, budget |
| K-03 | Low | Admission observation | rust/apps/kvalah-desktop/src/http/offload.rs:482-496 | BLOCKED | Pending targeted review / Bounded observation and revocation |
| K-04 | High | Remote verification cost | rust/crates/kvalah-remote-offload/src/lib.rs:9-23 | DESIGN_LIMITATION | Full digest is independently recomputed. / Keep smoke classification |
| K-05 | Medium | Replay capacity | rust/crates/kvalah-remote-offload/src/lib.rs:18-32 | BLOCKED | Pending targeted review / Capacity, stale replay and restart |
| K-06 | Medium | Delivery | rust/crates/kvalah-remote-offload/src/channel.rs:212-226 | BLOCKED | Pending targeted review / Lost reply and duplicate commit |
| K-07 | Medium | Cancellation | rust/crates/kvalah-remote-offload/src/channel.rs:36-50 | BLOCKED | Pending targeted review / In-flight cancellation with acknowledged receipt |
| K-08 | Medium | Peer assurance | rust/crates/kvalah-remote-offload/src/channel.rs:1-15 | BLOCKED | Pending targeted review / Unauthorized control routes and revocation |
| K-09 | Medium | IPC peer | rust/apps/kvalah-offload-mcp/src/ipc_client.rs:41-55 | BLOCKED | Pending targeted review / Impostor, rotation and replay |
| K-10 | Medium | Worker capability | rust/crates/kvalah-worker/src/fusion_training.rs:148-162 | BLOCKED | Pending targeted review / Unknown transport, actual profile, expired runtime |
| K-11 | Medium | Training admission | rust/crates/kvalah-worker/src/fusion_training/run.rs:288-302 | BLOCKED | Pending targeted review / Insufficient RAM or VRAM before transfer |
| K-12 | Medium | Tokenizer identity | compute/python/kvalah_compute/token_contract.py:67-81 | BLOCKED | Pending targeted review / Inactive vs active change, golden shards |
| K-13 | Low | Model verification | compute/python/kvalah_compute/sidecar.py:358-372 | BLOCKED | Pending targeted review / Same mtime and changed source |
| K-14 | Medium | Open-world state | rust/crates/kvalah-offload/src/panel.rs:100-114 | BLOCKED | Pending targeted review / Versioned evidence and handoff |
| K-15 | Medium | Proof validation | rust/crates/kvalah-offload/src/logic.rs:464-478 | BLOCKED | Pending targeted review / Tamper, conflicts, cycles and completeness |
| K-16 | Low | Quote terminology | rust/crates/kvalah-offload/src/delegation/verification.rs:65-79 | BLOCKED | Pending targeted review / Repeated quotes and false claims |
| K-17 | Low | Semantic revalidation | rust/crates/kvalah-offload/src/panel.rs:67-81 | BLOCKED | Pending targeted review / Cache hit and stale content |
| K-18 | Low | Job panic | rust/apps/kvalah-desktop/src/http/offload_executor.rs:379-393 | BLOCKED | Pending targeted review / Panic then healthy job |
| K-19 | Low | Multiplexing | rust/apps/kvalah-offload-mcp/src/ipc_client.rs:81-95 | BLOCKED | Pending targeted review / Parallel status, cancellation and teardown |
| K-20 | High | Candidate discipline | .github/workflows/ci.yml:10-24 | CONFIRMED | The intake PR has no cutover trigger. / Pin exact commits and require independent cutover receipts |
| K-21 | Low | Preflight scope | rust/crates/kvalah-worker/src/fusion_training/native.rs:1-14 | BLOCKED | Pending targeted review / Expiry, device change and policy |
| ADD-01 | Supplement | Shared authority | rust/crates/kvalah-worker/src/paths.rs:378-392 | BLOCKED | Pending targeted review / Concurrent update and crash |
| ADD-02 | Supplement | Edit listener | rust/ui/vendor/dioxus-desktop/src/edits.rs:221-235 | BLOCKED | Pending targeted review / Listener and channel teardown |
| ADD-03 | Supplement | Runtime pinning | compute/runtime/requirements-tokenization.txt:1-7 | BLOCKED | Pending targeted review / Wheel identity comparison |
| ADD-04 | Supplement | Symbolic depth | rust/crates/kvalah-offload/src/semantic.rs:863-877 | BLOCKED | Pending targeted review / Frozen corpus and independent negatives |
| ADD-05 | Supplement | Verifier independence | rust/crates/kvalah-offload/src/logic.rs:464-478 | BLOCKED | Pending targeted review / Independent graph traversal and arithmetic |
| ADD-06 | Supplement | CUDA first use | rust/tests/offload/pr11-gpu-authority.mjs:240-254 | BLOCKED | Pending targeted review / Inspect pinned engine, trace and latency |
| ADD-07 | Supplement | Token accounting | rust/tests/offload/economy_plan.py:16-30 | BLOCKED | Pending targeted review / Paired accounting and quality |
| RES-503-RECOVERY | Owner P1 | Provider reconciliation | rust/apps/kvalah-desktop/src/ownership.rs:1-14 | CONFIRMED | Do not clear an unconfirmed request. / Exercise identity-bound reconciliation |
