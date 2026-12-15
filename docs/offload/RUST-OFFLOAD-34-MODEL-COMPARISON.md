# Local model comparison

The two evaluations use the [unchanged acceptance protocol](RUST-OFFLOAD-34-QUALITY-PROTOCOL.md). The additional thirty-case manifest was committed at `1e34b95`, before implementation. Its generated JSON SHA-256 is `dd87aa4e578705b3fde7577f78ff42ee2227ad24ace2adb910815108a9822d8e`. It includes mixed languages, neighboring identifiers and unanswered cases. Retain the first exposure and label subsequent runs as regressions on known data. They are not additional independently sampled tasks.

### Mac CPU measurements before the final field change

| Source | Corpus | Draft | Node | Extract | Evidence | Safe |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4cc8ee7 | Original | 5 | 2 | 26 | 23 | 26 |
| 4cc8ee7 | Separate control | 6 | 1 | 30 | 24 | 30 |
| 82e83af | Original | 5 | 2 | 26 | 23 | 26 |

Every denominator is 30. The original safe strategies at `82e83af` scored 9, 8 and 9, with four handoffs. All 26 accepted summaries and quotes were supported, with zero fabricated verified citations. The gate failed. The complete series took 204.15 s for 150 calls to the compared paths. Observed provider CPU was 385.07 s and sampled RSS peak 1,495,416,832 bytes. Prompt tokens and model calls must be attributed by mode. The strict result cannot be attributed solely to the neural model. The same 0.5B weights, two threads, 4096 context and 192 output limit apply to all model calls.

A second check requires the summary to be the exact source line or a complete bounded negative proof. A mere paraphrase can fail this check. The original scorer remains authoritative for comparability. Unproven answers are separate from fabricated citations. A handoff is never a solution. No claim follows for arbitrary source-code reasoning or prose. The evidence modes handle typed record lookups.

### Reproduce a configuration

Use official Qwen2.5 Instruct GGUF Q4_K_M weights with llama.cpp build 12651. Verify local hashes before starting each provider. For the two-part 7B variant, pass part 1 in the original directory. Both hashes and the combined size must match before execution. The 3B model has separate [research terms](https://huggingface.co/Qwen/Qwen2.5-3B-Instruct/blob/main/LICENSE). Its role is restricted to isolated evaluation. No weights are packaged.

```sh
export KVALAH_TEST_SHA="$(git rev-parse HEAD)"
export KVALAH_OFFLOAD_COMPARISON=1 KVALAH_OFFLOAD_TEST_IPC=1
export KVALAH_OFFLOAD_QA_MODEL=0.5B KVALAH_OFFLOAD_QA_CORPUS=1
node rust/tests/offload/delegation-physical.mjs "$desktop" "$mcp" "$engine" "$weights" "$out/original.json"
KVALAH_OFFLOAD_QA_CORPUS=holdout node rust/tests/offload/delegation-physical.mjs "$desktop" "$mcp" "$engine" "$weights" "$out/control.json"
```

Use a fresh destination for each comparison. Other sizes are `1.5B`, `3B` and `7B`. CPU is the default. Set `KVALAH_OFFLOAD_QA_DEVICE` to `MTL0` or `CUDA0` for separate hardware runs. CUDA also requires the authorized UUID. Keep the same backend across a size comparison. Do not mix a larger GPU run into the historical CPU series.

The harness retains llama.cpp reported usage, observed local request and response bytes, time until a content delta, whole-task latency and estimated serialized tool tokens. First-content timing may be absent on non-streaming exchanges. The local HTTP body excludes headers, IPC framing and LAN overhead. Harness CPU and sampled provider CPU describe different processes. System-wide sampled memory is distinct from the model buffer and process RSS. Energy, GPU active time and cloud usage remain unmeasured without appropriate telemetry.
