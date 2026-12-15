# RUST-NEXT-04 — native shared runtime

The recovery integration branch joins the L3 fix and the L4 queue and analysis-cache foundations. The shared runtime is owned by the Rust Desktop profile writer. MCP's deterministic operations and model delegation can use its private IPC endpoint. The existing authenticated Desktop HTTP delegation endpoint submits to the same queue when shared mode is enabled.

Enable shared service with KVALAH_NATIVE_OFFLOAD=1 and KVALAH_NATIVE_OFFLOAD_IPC=1 in the owning Desktop process. A process which already receives the private Desktop ready record can configure a native MCP child with the endpoint and workspace credential from offloadIpc. Native MCP works with an empty PATH. Node Offload v0.4 remains the comparison oracle.

An LLM dispatch still uses Desktop's Governor, model provider, workload checks, durable ownership lease and quiescence proof. The queue coordinates callers and has no independent compute permit. A device credential can reserve the same model lane for a finite period but cannot dispatch a provider call.

## Physical acceptance

The native GPU harness takes a `model_loading` lease through the existing Desktop authority. It checks original host admission both before model load and with the model resident, then observes Chat and Offload dispatch and the provider slot. [Acceptance matrix](RUST-OFFLOAD-34-ACCEPTANCE-MATRIX.md)
