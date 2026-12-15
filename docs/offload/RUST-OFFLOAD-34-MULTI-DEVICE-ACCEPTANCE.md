# Physical acceptance of native Offload

Each row identifies a host, source and stage. The downloadable laboratory evidence and Draft PR #11 carry the later completion records and the final candidate SHA. Status applies only to the actual executions. No test uses the installed Kvalah profile.

| Checkpoint | MSI | ROG | MacBook |
| --- | --- | --- | --- |
| Local build at `82e83af` | Windows x64, MSVC | Windows x64, Rust 1.89 GNU. First mixed-toolchain binaries failed at runtime | Apple Silicon, Rust 1.89 |
| Native MCP and Desktop at this checkpoint | HTTP and IPC fixtures passed. 80 hashes, 10 clients, 0 pending | Initial HTTP harness omitted public assets. After fixing the staging manifest MCP still failed initialization under both PATH configurations | HTTP and IPC fixtures passed. 80 hashes, 10 clients, 0 pending |
| Device | RTX 5070 Laptop, 8151 MiB | RTX 2070, 8192 MiB | M1 Pro, 16 GiB unified |
| Physical inference | BLOCKED by UserActive at both GPU attempts | First two harness launches failed before GPU dispatch | 25/25 layers, 373.7 MiB MTL0 buffer |
| Other user | No authorized second account tested | No authorized second account tested | Existing QA principal unavailable over noninteractive SSH |
| Worker, Training, Fusion | No isolated admitted workload | No isolated admitted workload | No isolated admitted workload |

## Physical observations

On the Mac the Governor allowed the run after 349,335 ms. The real model-loading owner had generation 2 when resident buffers appeared. A submitted Offload request completed after the loader released. This proves overlap with the resident loader permit. It does not time the exact last GPU upload. Chat was observed in generation 6 with a busy slot, cancellation completed, and Offload completed before generation 8 settled. In the reverse direction, an Offload cancellation during generation 10 preceded Chat completion and release at 11. Two distinct MCP clients then submitted simultaneous model requests. Neither request established a second owner.

The disposable Desktop was killed during an observed model dispatch in generation 15. The outstanding caller received `LOCAL_MODEL_INTERRUPTED`. The durable fence retained the provider identity and generation. After endpoint and token rotation, the provider slot became idle. The next request completed at generation 17. Elapsed time from starting the crash probe through successor release was 1,286 ms. This includes request and successor work. It is not a pure restart measurement.

## Reproduction

Build both binaries with locked Cargo dependencies. Install the pinned Offload SDK dependencies with scripts disabled. Set `KVALAH_TEST_SHA` to the checked-out revision. The GPU runner takes absolute paths for Desktop, MCP, llama-server, the pinned 0.5B weights and a new report file. On Windows choose the full UUID returned by nvidia-smi and set `KVALAH_QA_CUDA_UUID` in the test process. The provider alone receives the one-device CUDA mask. A missing or ambiguous adapter, missing driver data, mismatched ordinal or absent GPU allocation precludes a pass. Never publish that UUID.

```sh
node --test rust/tests/offload/pr11-gpu-selection.test.mjs
node rust/tests/offload/pr11-gpu-authority.mjs "$desktop" "$mcp" "$engine" "$weights" "$out/gpu.json"
node rust/tests/offload/shared-load.mjs "$desktop" "$mcp" "$out/load.json"
KVALAH_OFFLOAD_TEST_IPC=1 node rust/tests/offload/delegation-sdk.mjs "$desktop" "$mcp" "$out/ipc.json"
```

The last two commands exercise the product transport with synthetic work. The SDK model is a scripted provider. The hash workload measures integrity and queue drainage separately from generation throughput.

## Later measurements on the same product code

At `0b1ee52`, physical RTX 5070 and Metal tests passed. The measured provider buffer was 373.73 MiB on CUDA and about 373.7 MiB on Metal. The Windows owner retained generation 14 after the interrupted call, with the successor released at 16 after 635 ms. On Mac the generations were 15 and 17, spanning 1411 ms. The same 80-request deterministic IPC load drained on MSI, Mac and ROG. The hosted macOS and Linux jobs independently observed an access denial for a different OS identity. Physical cross-user sessions are still a separate gate.

On RTX 2070 the diagnostic sample at 26.283 s still returned HTTP 503. At 27.286 s the endpoint returned 200. This observation was outside the 25 s residency limit, so it cannot count as a successful run. The dedicated CUDA cache grew during startup. The warm run reached the MCP call but could still time out. Record whether the cache was already populated. An isolated CUDA cache may be selected using the provider process environment. Never delete or seed a user's cache. The GPU comparison now requests the same verbose layer evidence as the contention probe. A successful health response alone gives no credit for placement. All verbose output must remain in the private synthetic lab.
