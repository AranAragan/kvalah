# Distributed execution boundary

**Remote Kvalah Offload task — NOT IMPLEMENTED.** The current queue runs on one Desktop. A local TCP origin, a Unix domain socket, a Windows named pipe and a remotely initiated QA script provide no proof of workload assignment between computers.

| Contract | Actual boundary | Consequence |
| --- | --- | --- |
| `rust/apps/kvalah-desktop/src/http/offload.rs` | `local_model` enforces local-only and rejects Fusion model names | A remote provider URL cannot substitute for a Worker |
| `rust/apps/kvalah-desktop/src/http/offload_executor.rs` | A submission binds workspace authority and input digest in the local service | No remote grant, result receipt or remote cancellation protocol |
| `rust/crates/kvalah-worker/src/fusion_training/run.rs` | Authorized Fusion training jobs download scoped shards before execution | Not a general-purpose MCP request envelope |
| `rust/tests/rust07final/physical-lan-mixed.mjs` | Tests llama.cpp distributed inference | Moving tensor computation does not authenticate a workspace delegation |

No MSI-to-ROG or MSI-to-Mac Offload throughput was measured. Inter-host task bytes, remote energy, cross-device speedup and cloud savings are NOT_MEASURED. The real local crash, EOF and ownership tests do not establish remote replay safety.

## Smallest independent extension

1. Negotiate a distinct, versioned read-only inference task capability under existing enrollment. Bind the originating workspace and policy, a redacted immutable snapshot, prompt version, model digest, decoding limits, owner and epoch. Never send absolute workspace access, raw device tokens or private caches.
2. Select a compatible device with authenticated telemetry. Issue an expiring grant only for its immutable content and execution ID. On that host require its own admission, Governor and local generation-fenced lease before placement or inference. Exclude failures without silently changing backend.
3. Persist intent before dispatch and distinguish started, observed, cancelled, terminal and committed. Return a signed receipt covering the request digest, job, generation, model, selected row IDs and usage. Check citations at the originating host. On a missing ACK reconcile durable receipts and require quiescence. Do not speculatively reassign.
4. Only then measure the same admitted input on both devices, including transfer, queue, loading, first content, cancellation, terminal confirmation, release and recovery. Independently fault each boundary with a missing Worker, disconnect, remote cancellation, expired lease, lost ACK, either process restarting, digest mismatch, insufficient memory, UserActive, unavailable GPU and reconnect. Require no double dispatch and no stale release. These remote cases remain NOT RUN.

The current change intentionally leaves Coordinator, Worker and GPU math unchanged. No network changes or credentials are required for the local record lane.
