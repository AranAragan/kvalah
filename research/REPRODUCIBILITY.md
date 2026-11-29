# Reproducibility

## Read-only verification of the public-review data

From the repository root, with Python 3:

```sh
python research/tools/check_evidence.py
```

This checks the bundle manifest, R60 round counts and token totals, reported NLL calculations, and Fusion-03 parent/mask/hash consistency. It does not train a model or independently reproduce the historic tensor values.

## Source code and software tests

Use a separate clean checkout of the historical dev.4 commit:
```sh
git clone https://github.com/AranAragan/kvalah.git kvalah-research
cd kvalah-research
git checkout --detach a6e4ed89f67aa3444df09210969bfc64639feaff
npm ci
npm run check
npm test
```

The full Python-dependent suite requires the Compute Python environment and optional legacy fixture; see the original [acceptance documentation](https://github.com/AranAragan/kvalah/blob/a6e4ed89f67aa3444df09210969bfc64639feaff/docs/compute/fusion/ADAPTIVE_DEV4_STATUS.md). Do not run new jobs on a live historical coordinator.

## R60 replay

Requires the original R0–R60 checkpoint and update archive, exact assignment blobs, pinned dataset and model snapshots, and the original audit scripts. The public-review bundle includes the dataset derivation manifest and measured metrics, not the full replay archive. The original owner retains it. A clean replay recipe and redistributable artifact plan should be completed before claiming full public reproducibility.

## Fusion-03 tensor replay

With NumPy installed and the original 16 content-addressed tensor files available in a separate read-only directory:

```sh
python research/tools/fusion03_tensor_audit.py --audit research/experiments/Fusion-03/audit-input.redacted.json --weights /path/to/weights --out fusion03-replay.json
```

This script validates F32 tensor layout, finite values, SHA-256, disjoint mask coverage and exact output bytes. The sanitized input retains only the fields needed by the auditor and relevant receipts. It cannot authenticate the original signed envelopes; original device identity fields were deliberately removed.
