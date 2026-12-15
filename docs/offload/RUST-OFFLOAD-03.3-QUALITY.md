# Record quality and semantic selection

The original gate stays at 27/30 plus the per-strategy minimum and zero fabricated verified citations in pr11-quality.mjs. Every handoff remains a miss. The same four IDs failed both methods across the archived comparisons.

| Case | Source limitation or verifier defect | Decision |
|---|---|---|
| d-absent-ru | Exact hall membership contains no opening time. The other ID has a time. | Parse membership separately and limit the negative search to the requested event time. |
| m-absent-ru | A flight in a timetable is distinct from a recorded arrival time. | The same localized contract works over a complete snapshot. |
| r-absent-ru | The caller gives only a tail. A different ID has a named owner. | Partial coverage cannot prove absence for the requested ID. |
| r-tail | A final-state question over truncated history lacks the preceding context. | Preserve partial-history even when the expected line is visible. |

The two complete cases were missed because the literal field grammar lacked this event-time form. No scorer change or extra credit for abstention. A directionally unambiguous relation can end in a second identifier. Ambiguous joins, empty values, conflicted or qualified records require handoff. Positive record support requires a field label or a recognized predicate. IDs and word overlap alone cannot establish a claim.

Read RUST-OFFLOAD-03.3-SELECTION-PROTOCOL.md for the frozen three-way selection test. Separate the first measurement from every rerun. A post-study regression checks that none of the unstructured interpretation questions receive an Extract proof. Keep the independent first score, including false positives. The study does not establish arbitrary reasoning, free-form summarization quality, or a general code review capability.

## Paired cost measurement

Do not use a paid endpoint without authorization. For each task, freeze the input snapshot, task and common configuration (model revision, schema policy, seed, cache condition, tool budget and scoring rubric) by SHA-256. Precommit an AB/BA order balanced within each model and cache stratum. Use new sessions. A reads the source. B delegates paths and verifies compact results. Score final answers blind. Include failed attempts, re-reads, corrections, abstentions and tool protocol costs. Report all pairs and the equal-quality subset separately.

Run python -B rust/tests/offload/paired_usage.py FILE.jsonl. Supply one JSON object per arm with pair, arm (baseline or variant), kind (usage or synthetic), order, snapshot, task, configuration, quality (correct, incorrect or abstained), wallMs, local (calls, input, output) and turns. Each turn needs receipt (unique SHA-256 of its retained provider receipt), input, cached, output and breakdown. Use the exact provider tokenizer and serialized requests. Partition input once into source, schema, arguments, response, verification, retry and other. Assign retries first, verification next, then tool categories. Newly generated tool arguments are already counted in output. Count them as input only on later turns if actually replayed. Cached is a subset of input. Local counts are separate. Do not infer usage from byte counts. If receipts or a reconcilable partition are missing, report NOT_MEASURED. No price or savings is imputed. The instrument checks arithmetic and pairing, it cannot authenticate vendor receipts. See test_paired_usage.py for synthetic examples.
