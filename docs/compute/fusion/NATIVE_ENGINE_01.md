# Native engine 01

This is an opt-in experiment in a disposable Desktop laboratory profile.
The production registration, chat route, installers and release channels stay unchanged.

## Control and state ownership

Paths below start at rust/apps/kvalah-desktop/src or rust/crates.

| Boundary | Input and durable owner | Cancellation, admission and check |
| --- | --- | --- |
| Desktop | main.rs validates a laboratory marker. http/compute/physical/pair.rs opens a private enrollment, checks Job, pins, limits and pair.lock. | The operator can revoke a profile. Test invalid role, dataset, task and version before starting a stage. |
| Resource | ownership.rs and ownership/{domain,limits,budget,recovery} bind the physical pool, process identity, generation and accounting in the shared authority. kvalah-governor broker, policy, resources and interactive apply local sensor and user constraints. | Cancel the owned tree. Release only on confirmed quiescence. Check the ledger and the next admission. A timeout leaves an uncertain owner protected. |
| Transport | kvalah-transport duplex Pair and kvalah-coordinator paired/link bind the TLS peer, exporter, session and signed sequence. The coordinator normally listens or dials the owner rendezvous. The direct third peer listens in the legacy trio. | Close the session, preserve signed frames. Check replay and pin mismatches. HTTPS Worker leases and rebind have separate trust roots. |
| Training | paired/cohort, schedule and barrier bind probe, index order, frozen A, parent and allocations. paired/rounds owns journal and seals. | A logical shard is independent of physical slots. All enrolled members including a skip owe a seal. Test incomplete barrier and replay before commit. |
| Arithmetic | physical.rs owns the monitored process and signs receipts. Python cohort_stage loads all safetensors, performs torch CUDA or MLX forward/backward, materializes gradients on CPU and runs local NumPy Adam. | Stop at any monitor check, retry only from a proven boundary. Check masks, losses, indices, update and cold export. |
| Other paths | kvalah-worker fusion_training and fusion_evaluation, kvalah-coordinator evaluation and storage CAS/outbox retain their own assignments and recovery. GGUF uses kvalah-inference engine/provider/pool with llama.cpp. paired/pipeline/window owns split KV. | Preserve interactive Stop, token latency, Offload and prefill recovery. Dioxus pairs and compute_limits are clients of Desktop. |

## Comparison

Keep route-043 strictly bound to perf-A-4 and perf-B-4. The reference is Qwen2.5-0.5B-Instruct at revision 7ae557604adf67be50417f59c2c2f167def9a775.
Use the frozen recipe in COHORT_041 with the 04.3 input fingerprints. Compare twelve rounds, three logical shards, four steps per call and eight examples per step. No optimizer state crosses a call. Use separate evaluation-only profiles. The previously opened EN/RU set measures regression only.

The primary independent queue metric is 3600 times the number of unique timely, verified packets divided by elapsed seconds through durable acceptance. Report true-label accuracy independently, terminal ACK time separately, cold and resident sessions separately, and paired changes relative to MSI. No transfer of queue results to interactive latency or synchronous training. Private inputs, pins, traces and device evidence remain outside source control.

## Isolated operation

Use an enrolled copy in the existing private lab, a disposable profile per experiment and the shared host authority described in RUST_PHYSICAL_LAB. Supply the model, interpreter and approved inputs locally. Never expose enrollment, keys, token IDs, labels, activations or adapters in a public reproduction. A job name does not transfer a prior registration or consent.

1. Start with the approved setup from COHORT_041. Pin the physical member list and model revision identically on both sides. The generation must be positive. Use one seed (39017) and limit 1. Approval must cover training or forward evaluation, each participant and the actual data class. Do not place held-out inputs on workers.
2. For the training control retain the old recipe. To select the experiment, set the task to `engine01-1` or `engine01-3`, an experiment with the `engine01-` prefix, and prompt `engine01-r1` for the NumPy control or `engine01-r2` for Rust FP32 Adam. For a local placement forecast, provide the operator's calibration.json and use `kvalah-desktop PROFILE --engine-plan`. Re-enroll only the selected participants. R3 enforces this selection before launch. Placement does not split a four-step trajectory.
3. Start a synchronous training peer with `kvalah-desktop PROFILE --pair-run` and start the origin last. Matrix operations and autograd run in one Python child per stage. Rust verifies the parent, handles the optimizer dialogue for each step, validates the signed stage result and persists the round. Recreate a separate evaluator at the origin from sealed checkpoints and enable holdout there only. Use `--cohort-eval` for cold scoring.
4. Queue tasks use `queue01-1` (t0/t1), `queue01-2r` (t2r), `queue01-2m` (t2m) or `queue01-3` (t3e/t3a/t3f). Prefix the experiment and prompt suffix with `queue01-`. Provision the exact pinned queue and independent reference at the origin only. T0 invokes the same forward kernel directly, so this comparison isolates dispatch overhead. It does not time a legacy API. On the owner's private, passive rendezvous each enrolled peer starts `--engine-worker` once. Start the origin with `--pair-run`. Only one eight-row grant can be active per worker. The pins and TLS channel bind the signed messages. This route has a separate trust domain from production HTTPS enrollment.
5. The operator-selected recovery fixture uses t3f or the explicit two-peer diagnostic `queue01-recovery`. On the reserved warm packet it closes only the test transport, permits one forward during a 30-second window, reconnects and loses the ACK after durable commit. A clean pending exit permits one bounded supervised restart. The worker resends the exact outbox record after a new session and grant checks. An unexpected dropout or unknown executor outcome requires reconciliation. A matching durable duplicate earns zero extra credit. Count only matching, timely packets for throughput. Score true labels separately.
6. In the Windows preview supply a disposable `--profile-base` and an explicitly enrolled `--pair-profile`. Stop via the preview or `kvalah-desktop PROFILE --engine-stop`. This records local revocation. Wait for proven process exit, ownership settlement and any outstanding acknowledgements. Keep unresolved evidence and the fence. To return to the usual path, launch without a paired profile or select a separate approved control profile. Never clear the ledger or an uncertain owner to change modes.

### Restricted tail experiment

For trusted QA only. Use `python compute/python/pack_engine_tail.py SNAPSHOT/model.safetensors EMPTY_DEST` with the authorized source to produce the pinned BF16 subset. The tied embedding is also the output projection, so the entire vocabulary remains. The local `engine01-export` run emits FP16 inputs immediately before layer 20. After independently verifying the signed export and its digest, use `kvalah-desktop PROFILE --engine-boundary apple_pair PRODUCER_GIT_SHA RESULT_SHA256`. This creates a private boundary-apple_pair.json. Stage it as boundary.json with only the listed x<ID>.bin activation packets, manifest.json and tail.safetensors. Use scope all for local replay. Retain only the packets assigned to the worker plus the probe. The enrolled `engine01-tail-<lowercase SHA256 of boundary.json>` binds their indices, lengths, targets, masks and digests. For the two-member diagnostic use `engine01-2m` with a full R2 origin. The Apple tail retains logical shard 1. Local replay uses all three shards. Block access to the source model and caches, independently verify the policy, and reject any changed package. The private staging helper is a lab prerequisite. The engine does not download a checkpoint from a user URL. The MLX cross-backend cut missed the numerical logit tolerance in the lab. Keep it out of deployment.

### Reproduction without private data

Run from the repository root with the pinned toolchain and locked dependencies. The Rust optimizer and malformed-input tests require no Python or GPU. The independent oracle requires a local NumPy installation.

```sh
cd rust
cargo test --locked -p kvalah-coordinator engine01
cargo test --locked -p kvalah-coordinator queue01
cargo test --locked -p kvalah-desktop
cargo test --manifest-path ui/Cargo.toml --locked pairs::
cargo build --locked -p kvalah-coordinator --example engine01_reference
python ../compute/python/tests/engine01_oracle.py target/debug/examples/engine01_reference
```

Use the platform executable suffix and the configured Cargo target directory when applicable. Production activation, public peers, offline training, performance guarantees and production credential rotation are outside the demonstrated coverage.
