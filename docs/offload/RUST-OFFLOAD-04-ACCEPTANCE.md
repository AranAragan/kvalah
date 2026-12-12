# RUST-NEXT-04 — acceptance

**RUST_OFFLOAD_L4_PARTIAL**

| Criterion | Status | Evidence |
|---|---|---|
| Workspace-scoped opt-in AST/Graph cache | Implemented | Rust regression tests and native stdio integration |
| Independent bounded scheduling and subscriber cancellation | Implemented | Queue unit tests with ten clients and terminal acknowledgments |
| Native IPC service, device lease and secure handoff | Open | Depends on a shared service authenticated to the existing resource authority |
| Real Chat, Training, Fusion and Worker contention and recovery | Open | Standalone queue cannot prove GPU lifecycle |
| LLM result cache and approved persistent mode | Open | Requires stable Stage B model/tokenizer/verification identity |
| Merge and post-merge CI | Pending acceptance | Required device and service criteria remain open |

No service capabilities are advertised by the MCP on this Stage C branch. Keep the branch separate until Stage B's integration and the end-to-end service gates are complete.
