# Expert Fusion v0.10.0-fusion.1.dev.3

The test builds use `b7c061659571865fa25e15a44f0cf5b3ea91045c` and the annotated tag `fusion-audit/0.10.0-fusion.1.dev.3`. The release workflow was not triggered.

The local RTX 5070 runs used verified Ministral 3B NF4, a 128-token maximum context, and read-only R60 Train fixtures in isolated processes. FFA-LoRA, LoRA, FFN, Router and Loop each executed five optimizer steps. Router and Loop checkpoints were loaded into fresh inference processes. Cached and uncached generation produced the same eight tokens for the same prompt. This is functional evidence from one GPU. It does not measure specialized holdout quality or three-device federated performance.

In an additional four-position comparison with English and Russian prompts, the highest-scoring token matched at every position for the one-pass and Loop configurations. The largest absolute logit differences were 0.21875 for one pass and 0.375 for Loop. Both exceed the 0.2 exploratory cutoff in the Russian case. Cache lengths matched the expected 26 and 28 logical attention slots. The result establishes top-token agreement for the tested prompts and reports the numerical differences explicitly.

The dev.2 native inference trial exposed MistralCommon's serving prompt requirement. Dev.3 uses the shared local prefix tokenizer. The audit retains the failure log and the successful dev.3 trial. The CUDA trial manifest and weights should be treated as experiment output. Publication requires a production composition and trusted Validation.

Windows dev.2 full regression ran 175 tests and finished with 164 passed, 11 skipped and 0 failures. The dev.3 focused regression reported pass 17, fail 0, skipped 0. The packaged Windows dev.3 smoke finished and produced 13 screenshots. GitHub Actions built and exercised the macOS ARM64 updater on a hosted runner.

The mandatory physical experiment remains open. ROG RTX 2070 and MacBook M1 Pro were offline in the coordinator. Cross-host forward/backward, autonomous regional aggregation, real P2P, full-size expert placement and specialized holdout quality remain open. R60 has not been changed.

[Draft PR](https://github.com/AranAragan/kvalah/pull/3) · [CI run](https://github.com/AranAragan/kvalah/actions/runs/46066546075) · [macOS ARM64](https://github.com/AranAragan/kvalah/actions/runs/46066546075/artifacts/15230877696)
