# Limitations and evidence boundaries

- Results are from one small owner-operated LAN and a small group-split corpus. No multi-seed or independent external replication has been demonstrated.
- R60 improves token prediction, not established downstream task performance. The centralized baseline is stronger under the tested budget. Network and cold-start overhead are substantial.
- Fusion-03 is a negative convergence result, not a successful new reasoning model. All five trained candidates failed validation. A correct reducer does not validate the optimization method.
- Expert labels are not evidence of specialization. A separate, leakage-audited domain holdout is required.
- Native MLX Fusion training, strict 10% duty limits, full cross-host Ministral pipeline, internet-scale P2P and 100B model training remain unvalidated at the research baseline.
- Exact Fusion-03 weight-file replay requires the privately retained artifacts. SHA-256 hashes and archived audit outputs are not substitutes for them.
- Software tests, simulated traces, CPU references and physical GPU measurements must be labeled separately. The later follow-up commit shares the same package version but is not the measured baseline.
- The source dataset has only heuristic privacy screening. Raw conversations, private logs, keys, certificates, original device IDs, and model weights are intentionally excluded from this review bundle. License and redistribution review is still required before sharing additional artifacts.
