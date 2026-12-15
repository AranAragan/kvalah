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
