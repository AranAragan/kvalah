# Kvalah Compute — research overview

**Status:** experimental, independent research; not a Mistral AI project or a claim of partnership.

Kvalah is an MIT-licensed local coding agent with a research track for community-driven distributed fine-tuning and modular expansion of open-weight language models. The immediate question is whether heterogeneous consumer devices can contribute useful updates safely and reproducibly.

## Evidence at a glance

| Study | Result | Scope |
|---|---|---|
| R60 | Test NLL 2.132783 → 1.873763 | Three-device FFA-LoRA; central control 1.700102, serial FedAvg 1.871097 |
| Compute v0.3 | 49 cache hits over 50 resident jobs | RTX 5070; not an optimized fleet rerun |
| Fusion dev.3 | 25 optimizer steps across FFA-LoRA, LoRA, FFN, Router and Loop | Single RTX 5070; functional smoke |
| Fusion-01 | Code/Math experts completed five rounds each | Shared corpus; no specialized holdout claim |
| Fusion-03 | 9,437,184 FFN parameters across two devices; 30/30 tensor comparisons exact | Disjoint masks, five rounds; quality failed |

Start with [results](RESULTS.md), [architecture](ARCHITECTURE.md), [reproducibility](REPRODUCIBILITY.md), [limitations](LIMITATIONS.md) and [research roadmap](ROADMAP.md).

Source snapshots: [Fusion dev.3](https://github.com/AranAragan/kvalah/tree/b7c061659571865fa25e15a44f0cf5b3ea91045c), [Fusion dev.4](https://github.com/AranAragan/kvalah/tree/a6e4ed89f67aa3444df09210969bfc64639feaff). A later dev.4 follow-up [7e01c36](https://github.com/AranAragan/kvalah/commit/7e01c36) is not the same experimental baseline. R60 predates Fusion; its original source revision still needs to be matched to a Git commit.

The public-review bundle contains selected measurements and redacted metadata. It is not a full release or a self-contained replay archive. See [provenance](PROVENANCE.md).
