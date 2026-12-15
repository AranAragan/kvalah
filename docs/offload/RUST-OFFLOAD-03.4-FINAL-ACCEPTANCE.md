# PR 11 decision

**PR11_PARTIAL_WITH_EVIDENCE**

At d698251 the three hosted Native Offload jobs returned SHA-bound mandatory receipts with 80 requests each. The historical 28/30 criterion is unchanged. Independent 12-case CPU Qwen 0.5B results scored 12 Extract, 12 Safe, 8 Evidence and 0 Draft under the exact claim rubric. Two Draft calls reached the existing output bound. Extract used zero model calls. This small synthetic study cannot certify unrestricted reasoning. Safe and Extract also ran against the original 30 records on CUDA and Metal.

The current evidence index records final source, CI run IDs and physical receipts separately. No cross-revision test inheritance. Remaining gates include the primary Windows timeout, cold CUDA, physical cross-user IPC, and signed Worker, Training and Fusion contention. Preserve the original HTTP deadline and ARM64 conflict incidents as unresolved historical observations.

Review the parser, evidence verification and mandatory CI infrastructure separately from optional model deployment. Keep experimental capabilities opt-in until hardware acceptance. This is a review suggestion only. No merge, tag, release or production change is authorized by this document.
