# Adaptive Expert Fusion dev.4 development audit

Source baseline is `b7c061659571865fa25e15a44f0cf5b3ea91045c` in the existing experimental branch. This audit tracks the work against the numbering of the adaptive-training specification. Results for the existing Fusion‑01 deployment and for the isolated dev.4 tests refer to separate environments.

| Requirement | Status | Scope and outstanding evidence |
| --- | --- | --- |
| 7. Scheduler observability | IMPLEMENTED | The claim response identifies the run, round, decision, device and available/required resources. A bounded SQLite table keeps the latest decision per device and round and rate-limits duplicate writes. The Worker preserves the Fusion reason when the ordinary Compute queue is empty. |
| 8. Work states | IMPLEMENTED | Active work is derived from live leases and their progress instead of the expert lifecycle. The UI shows waiting, provisioning, download, model load, training, upload, evaluation, committed rounds and individual receipts. |
| 9. Memory calibration | IMPLEMENTED IN PART · ESTIMATED | The memory registry keys worker-job peaks by exact device, runtime, model, precision, expert schema, tensor mask, context and training settings. Observations can raise the admission floor with margin. The dedicated profiler and its full cold/warm CUDA and MLX matrix remain open. |
| 10. Live hardware telemetry | IMPLEMENTED IN PART | NVIDIA `memory.free` takes precedence. A zero `memory.used` alone yields an unknown value. Fusion rejects stale samples and missing NVIDIA temperature. The signed lease is rechecked locally. MLX unified memory remains an estimate pending a separate profiler. |
| 11–13. Adaptive workload | IMPLEMENTED IN PART | Optional measured wall time bounds next-round local steps. Input allocation stays contiguous and step-aligned. Quorum, supervision masks and the global token budget apply to unequal slot sizes. Adaptive context, precision, optimizer, microbatch and activation checkpointing remain open. |
| 14A. Independent placement | EXISTING | Versioned LoRA and FFN experts and resource-aware placement remain available. Automatic width and rank selection remain open. |
| 14B–15. Partial updates | IMPLEMENTED · MEASURED ON CPU | The coordinator assigns whole trainable tensors by layer and signs the mask and parent. Workers load the full checkpoint and train only the assigned tensors. The block reducer uses a separate token denominator for each tensor and preserves parent bytes where no update was submitted. Tests cover overlapping and disjoint contributions, missing coverage and frozen tensors. |
| 14C, 23–24. Pipeline and hierarchy | NOT TESTED | Cross-host forward/backward, stage recovery and a production hierarchy remain open. Local reference gradients and offline grouped aggregation remain available. |
| 16. Replanning | IMPLEMENTED IN PART | The Worker can return an uncommitted lease at a resource guard. A replacement receives the unchanged parent, original data and mask. The next committed round can change work size. In-round resizing remains open. |
| 17–18. Provisioning and transfer | EXISTING · MEASURED ON CPU | Signed delivery, artifact cache, outbox, chunk resume and commit receipts remain in the Worker path. The coordinator budgets download and update traffic. Extending the 4 GiB artifact profile remains open. |
| 19–22. Router, FFN, Loop and expansion | EXISTING · NOT TESTED FOR DEV.4 EXTENSIONS | The validated Torch lifecycle, saved Router and Loop weights, and candidate expansion are inherited from dev.3. Persistent Router/Loop optimizer state, the full FFN hardware matrix and larger on-demand expert placement remain open. |
| 25. P2P and storage | NOT TESTED | Production peer serving, independent storage clients and physical multi-source delivery remain open. |
| 26–30. GUI | IMPLEMENTED IN PART | Start preview shows device eligibility and memory, explicit queueing is available, expert jobs display actual stages, and diagnostics can be exported. Successful operations clear the previous error for that control area. The automatic multi-expert wizard and visual topology remain open. |
| 31. Historical measurements | IMPLEMENTED | Receipts store immutable per-task compute, download and sampled upload wall time, model load, token counts and available accelerator peaks. Historical rows without those measurements remain blank. Retry downtime and energy are outside this snapshot. |
| 32. Native MLX | BLOCKED FOR HARDWARE PROFILING | See the measured live snapshot below. Holding a recent heartbeat and passing ordinary preflight do not establish enough unified memory for a Fusion job. The physical MLX matrix and CUDA/MLX numerical parity remain open. |
| 33. Preservation | IMPLEMENTED | The existing live database and weights were inspected read-only. Migration takes a protected SQLite backup before adding queue diagnostics. R60 research artifacts remain untouched. |
| 34. Hardware A | MEASURED IN PART | The existing MSI and ROG runs each committed five rounds. MacBook has zero committed rounds. Three-way integration remains open. |
| 35–39. Hardware B–D, design and scale | NOT TESTED | The adaptive three-device comparison, specialized holdout research, volunteer duty-cycle audit, 100B planning and network-level load matrix remain open. |
| 40–42. Tests and delivery | IN PROGRESS | Test logs and screenshots accompany the build evidence. macOS CI verifies the original DMG and ZIP signatures before the update helper and launches the original ARM64 bundle. The final acceptance and release gate remains open. |

## Existing Fusion‑01 investigation

The coordinator database showed Code Expert and Math Expert at version 6, with five committed rounds each. The observed Validation NLLs were 1.73657 and 1.81451 on the shared dataset. SHA‑256 matched the stored checkpoints for both experts and for the initial Language Expert checkpoint. These are functional results on the shared corpus.

At the observed polling point, the Mac had a matching model variant, Fusion opt-in and ordinary preflight at context 256. Language Expert had zero leases. RAM reported by the worker was 4,187,766,784 bytes (3.90 GiB). Replaying its persisted run configuration through admission required 8,294,128,180 bytes (7.72 GiB). This reproduces the current admission decision. The measured peak of an equivalent native MLX job remains unknown.

The ROG snapshot reported `vram_used_bytes` as zero. Dev.4 expects a valid direct free-memory observation or a usable nonzero used-memory sample before issuing a CUDA lease. The earlier ROG training record remains valid.

The first dev.4 ARM64 PR build produced a valid DMG checksum and a bundle that failed strict signature verification. Electron-builder skipped signing under the pull-request default. The PR package job explicitly permits ad-hoc signing without signing secrets. This verifies bundle integrity independently of the update helper. Developer ID signing and notarization are still needed for public macOS distribution.

## Reproduce the software checks

```powershell
$env:KVALAH_COMPUTE_PYTHON = 'path/to/compute/python.exe'
$env:CUDA_VISIBLE_DEVICES = ''
node --test --test-concurrency=1 test/fusion-production.test.mjs test/fusion.test.mjs test/compute2-stability.test.mjs test/compute2-e2e.test.mjs
node scripts/fusion-desktop-smoke.mjs path/to/kvalah.exe research/fusion-dev4-desktop
```

Use an isolated profile. The synthetic tensors exercise aggregation arithmetic. The CPU HTTPS integration runs actual Torch sidecar jobs and a real coordinator. A dev.4 launch on the physical fleet is a separate verification step.
