# Experimental results

## R60: federated FFA-LoRA

Backbone: Ministral 3B Instruct, source revision `ef287ce8b4b5f858eaf679e9d6402265beb8624f`. CUDA NF4 on RTX 5070 Laptop and RTX 2070 Laptop (8 GB each); MLX 4-bit on M1 Pro (16 GB unified memory). FFA-LoRA freezes A and updates B: rank 8, alpha 16, 1,064,960 trainable parameters. The corpus derives from OpenAssistant/oasst1, pinned in [dataset manifest](experiments/R60/dataset-manifest.json). Group-aware splits: 3,635 train, 372 validation, 273 test.

| Checkpoint | Test NLL | Token accuracy |
|---|---:|---:|
| R0 | 2.132783 | 53.75% |
| R10 | 2.080364 | 54.47% |
| R60 | 1.873763 | 57.24% |
| Centralized continuation from R10 | 1.700102 | 60.04% |
| Serial FedAvg continuation from R10 | 1.871097 | 57.28% |

The last 50 rounds and both controls used the same 1,500 training examples and 172,536 supervised tokens. Controls use a single RTX 5070 with NF4/BF16 and SGD, learning rate 0.001, clip 1. The historical distributed run uses heterogeneous precision. The central optimizer updates after every example, unlike FedAvg; this is a budget-matched comparison, not isolation of every variable.

The original audit reports bit-exact replay of all 60 rounds and unchanged bytes of 52 frozen A tensors. PEFT export tensors matched, but the actual inference logits were not bit-identical (five matching top-1 results; maximum absolute difference 0.171875). On a small blind panel of ten tasks, R0/R10/R60 scored 29/31/27 out of 60; 16 of 30 outputs were truncated. No improvement in practical task performance was established.

Research continuation took 16,599.28 s of elapsed time (including retry and evaluation) and 916.18 device-seconds of reported training compute. Centralized/serial compute took 433.55/423.35 s. Full local session times were 514.31 s and at least 565.79 s respectively; the latter excludes gaps between recorded segments. These measurements do not demonstrate distributed speedup.

Data: [quality](experiments/R60/quality.csv), [round summary](experiments/R60/audit-summary.json), [test evaluation](experiments/R60/test-evaluation.jsonl).

## Compute v0.3: residency and recovery

The measured RTX 5070 resident-run trace contains 50 jobs, 49 cache hits, cold-load time 15.943 s and median cache-hit task wall time 0.35836 s. Cold and cache-hit result SHA-256 matched in the reported parity check. This is not a fleet throughput comparison. The 10% duty-cycle replay is simulated; its mean is 9.97%, peak complete minute window 11.82%, and a synthetic 8.5 s operation yields 14.17%. Strict hardware duty compliance has not been demonstrated.

Data: [runtime summary](experiments/Compute-v03/runtime-summary.json), [runtime trace](experiments/Compute-v03/runtime-cuda.jsonl).

## Expert Fusion

### Dev.3 functional trial and Fusion-01

The dev.3 isolated RTX 5070 run completed five optimizer steps each for FFA-LoRA, LoRA, FFN, Router and Loop, at context 128. Cached and uncached generation returned the same eight tokens for a tested prompt; further four-position tests showed top-token agreement but logit differences exceeding 0.2 in the Russian case. This is not a general equivalence claim.

The dev.4 acceptance archive records pre-existing Code and Math expert runs with five committed rounds each, validation NLL 1.736571 and 1.814506 respectively, against control 2.146925. The Language expert on M1 Pro did not obtain a training lease. The expert names are labels, not demonstrated domain specialization.

### Fusion-02: expanded composition (operator-reported)

An additional FFN of width 512 on a single layer contains 4,718,592 parameters. Operator-reported results: five rounds, 1,913 supervised tokens, validation NLL 1.91852; three-expert composition validation NLL approximately 1.54508 versus 1.54847 for the earlier two-expert composition. This comparison does not isolate the FFN effect. Full run metadata and composition validation receipts have not been included in this bundle; these values must not be treated as independently verified. Composition and expert validation NLLs are not directly comparable.

### Fusion-03: partitioned FFN (physical two-GPU experiment)

Two adjacent layers (zero-based indices 15 and 16), width 512, three FP32 matrices per layer, total 9,437,184 trainable parameters. Both workers load the complete frozen backbone. Each trains one disjoint mask, starting from the same parent. Context 256; AdamW, learning rate 0.001, clipping 1, accumulation 1, adaptive 2–4 local steps. Five rounds committed ten updates and 3,791 supervised tokens.

| Round | Candidate validation NLL | Control |
|---|---:|---:|
| 1 | 2.152155 | 2.146925 |
| 2 | 2.252250 | 2.146925 |
| 3 | 3.939384 | 2.146925 |
| 4 | 5.799677 | 2.146925 |
| 5 | 4.697916 | 2.146925 |

All five versions failed the quality gate. Six checkpoints and ten update files passed a local read-only SHA-256 audit; 30/30 tensor comparisons matched byte for byte. This establishes disjoint-mask merge correctness for this run, not learning convergence or all overlapping-mask cases. The archived dev.4 CPU tests separately cover overlap. The original tensor files are not supplied in this bundle, so the byte-level audit cannot be rerun without obtaining those artifacts.

Reported compute time: 16.194 device-seconds out of 500.159 summed accepted-task wall seconds; elapsed time from initial checkpoint to final checkpoint approximately 71.77 minutes, excluding final validation. These denominators differ. Model loading, transmission and other overhead dominate the accepted-task measurements; time outside tasks is not fully attributed.

Possible contributors to degradation include learning rate, coupled-layer updates and residual scale. These are hypotheses, not established root causes.

Data: [redacted audit inputs](experiments/Fusion-03/audit-input.redacted.json), [tensor report](experiments/Fusion-03/tensor-report.redacted.json).

## Software acceptance

Dev.4 reports 166 passed, 13 skipped, zero failed in the final sequential Windows suite. The preceding parallel suite had two failures; the final rerun does not erase that observation. CI and installer hashes are documented in the [build evidence](experiments/Fusion-dev4/BUILD_PROVENANCE.md). This is software acceptance, not universal hardware certification.
