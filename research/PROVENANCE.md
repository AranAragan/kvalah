# Provenance

Selected data from owner-provided archives, reviewed on 2026-11-29. The three Compute/Fusion audit ZIP manifests matched all 154 listed member hashes. Archive hashes identify the supplied private originals, not the redacted files below. The R60 light archive omits weights; its original report describes a 530-file audit. Fusion-03 local replay result is supplied by the operator; its tensor payloads are not present.

| Source artifact | SHA-256 |
|---|---|
| `kvalah-compute-v0.3-audit-published.zip` | `f718ce6a1fc7fcea369dc465960eb4e6f20b6db29d749b33a9faaab93070a6d9` |
| `kvalah-fusion-dev3-acceptance.zip` | `9e092cde182292b4b8b280dc155b840e1b5b825b2537d6225d314c6de9898511` |
| `kvalah-fusion-dev4-preview-a6e4ed8-audit.zip` | `5b1436a5967b64cb1a5fd359c0bb9f52ae4386443ce93046df7ff8072bccc5a0` |
| `Kvalah-R60-light.zip` | `befb769a206b5673c0dfefe1e34b479d60d88228c2068d8009a92ca20b29b24b` |
| `fusion03-deep-audit.json` | `884a5d772ff9d7794d5e958ea1a733e9a27687701ee85285cb4434b9c78cb041` |
| `fusion03-tensor-report.json` | `d507a20b80b2e2355b403356ca7a652ec1517215bed4367454e9588fb6145c8a` |

The copied metrics retain source values; the R60 audit summary is an allowlisted projection. Fusion-03 identifiers were replaced by study/hardware labels and signed envelopes stripped; its report and input are redacted derivatives. No raw data or private keys are included. The build archive ties the dev.4 installer to a6e4ed8; the actual installed binary used during Fusion-03 has not been independently re-hashed in this review. Treat the linkage as owner-reported until verified. Fusion-02 is operator-reported pending full evidence. Original measurements must be retained privately unchanged.

## Installed application verification

The operator verified that the installed Windows application reports version 0.10.0-fusion.1.dev.4.

Three installed source files matched the retained a6e4ed8 build byte-for-byte:

| File | SHA-256 |
|---|---|
| compute/fusion/eligibility.mjs | 43e29a7aad1f616696965a4ecfb3f8b4199c1cc1bb070c55763f05462e1828e0 |
| compute/fusion/queue.mjs | 639f700531c8d167050ddd7af41dac38c2387f793adb48368af31616dd4ef22d |
| compute/worker/worker.mjs | 413dd7693121248f3e1d04bb2f8bad6da91221ebba70984f7d69aad67d55a72e |

This verifies the three inspected components at the time of inspection, not the complete historical execution environment.