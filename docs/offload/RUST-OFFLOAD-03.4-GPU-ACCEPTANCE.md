# Physical ownership boundary

Test source d69825142b9d2f7e94cebb443f628db239e345c4. The hardware harness uses a disposable Desktop, actual provider placement, live Governor, native IPC and its own single inference slot. Resource identity, leases and private logs are kept out of Git.

| Host | Inference ownership | Native training preparation |
|---|---|---|
| Primary Windows CUDA | First loading contender hit the original 35 s MCP deadline. Health took 20.859 s. Warm repeat passed with 869 ms health. Retain the failure. | Real runtime and independent official BF16 model verified. Static requirement 6,144,678,452 bytes versus 4,529,008,640 after VRAM reserve. PAUSED before runtime probe. |
| Secondary Windows CUDA | Warm bidirectional Chat and Offload, two clients and lost ACK recovery passed. Cold health failed twice. | 12 verified BF16 files copied, runtime checked, UserActive at model verification. |
| Apple Silicon | Metal Qwen 0.5B passed loading, two-way ordering, cancellation and lost ACK/restart. Larger-model headroom check refused 7B. | Independent 14 source and 12 output files matched the MLX manifest. Import succeeded. UserActive interrupted preflight. |

All three preflight attempts use default policy. No live device enrollment, training checkpoint or policy changes. No completed signed training or Fusion workload is inferred from a fixture, a load permit, or GPU inference. Both directions for Worker, Training and Fusion remain open. Require a signed disposable assignment, actual residency under its own owner and generation, a contending attempt, and proof of terminal release before proceeding. Recheck the instantaneous Governor state when naturally idle.

OS-principal rejection was observed on hosted Linux and macOS. Same-principal bad credentials cannot replace independent physical users. A second standard QA session able to open the identical endpoint is needed on each physical machine. Keep credentials and launch parameters outside Git.
