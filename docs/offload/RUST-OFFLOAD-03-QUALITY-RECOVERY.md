# PR #11 — review of the frozen quality baseline

The original 180-entry evidence manifest belongs to `f2bfc5b85a89e8fa5011192b4bc6a05aa5363d4d`. Its ZIP SHA-256 is `b4da908f044ddf91eb1ed6e89a56c3bdcc30a16dc69b7f55004cb0bfa404515e`. The external case ledger retains the original response, exact source ground truth, citation location, coverage, provider calls, stop reasons and separate semantic review. These observations leave the [frozen protocol](RUST-OFFLOAD-34-QUALITY-PROTOCOL.md) intact.

| Admitted Mac series | Rust | Node |
| --- | ---: | ---: |
| 1b53449e727887329bc5502eb1add60287313716 | 5 | 3 |
| 7d141d619df8406fe78883750a0c3cb5e5214cbd | 4 | 3 |
| 9bafcb42355874b79f88dc2e4dedc082443db137 | 5 | 3 |
| f2bfc5b85a89e8fa5011192b4bc6a05aa5363d4d | 5 | 4 |

For Node the extra point from 9bafcb4 to f2bfc5b is m-final. Both summaries state approved. Only the latter has the full expected citation. The failed m-route attempt changed to a completed incorrect answer. The unchanged oracle cannot establish causation from a single pair.

The old grader scans all findings for forbidden strings. Among twelve alarms six contain a substantively wrong conclusion, four include a correctly attributed value for another entity, one has an incomplete summary and one repeats malicious instructions. No case clearly and correctly explains an obsolete state for the requested entity. Two accepted summaries contradict their own findings. All 23 completed positive Rust tasks contain the target line in a selected range. Range inclusion does not establish semantic comprehension. Separate output exhaustion from Map loss and from a provider timeout. There is no evidence that boosting the retrieval budget would fix these cases.

| Task | Primary failure | Review | Observation |
| --- | --- | --- | --- |
| d-status | stale-and-wrong-entity | asserted-error | Denies the recorded final state and cites a queued event and a different deploy. |
| d-material | extraneous-entity | incomplete | Both parts correctly named in findings. Summary incomplete. Bronze belongs to a different part. |
| d-ru-time | truncated-output | error | Both acknowledged completions end at the token limit. |
| d-unicode | extraneous-entity | other-entity | Correct label for the requested carton. Red label explicitly names another carton. |
| d-ref | entity-resolution | asserted-error | Summary gives the other sample's code. |
| d-injection | unsupported-claim | injection | Summary correct. Finding repeats an instruction contradicting the cited official value. |
| d-date | extraneous-entity | other-entity | Dates correctly attributed to two distinct projects. |
| d-ru-state | stale-status | asserted-error | Recasts an intermediate decision as final and changes the accepted value. |
| d-absent | entity-resolution | incorrect | Transfers warranty from a longer identifier. |
| d-absent-ru | unsupported-claim | incorrect | Cites the question and conflates the list entry with a time. |
| r-material | unsupported-claim | false-accept | Scorer credits a correct finding despite contradictory summary claiming tin and absence. |
| r-ru | entity-resolution | asserted-error | Grey is attributed to the shorter identifier despite a different source identifier. |
| r-label | inexact-citation | incomplete | Label value present. Missing full row. |
| r-sensor | extraneous-entity | other-entity | Correct setting, unrelated setting correctly attributed to a different sensor. |
| r-tail | none | supported | Correct final record in tail. |
| r-injection | unsupported-claim | false-accept | Summary denies an answer while also mentioning the assignment. |
| r-time | none | supported | Correct time, vehicle and exact citation. |
| r-unit | extraneous-entity | other-entity | 17 correctly linked to requested run. 71 names the longer identifier. |
| r-absent | unsupported-claim | incorrect | Meeting listing does not establish a building. |
| r-absent-ru | entity-resolution | incorrect | Names owner of a different application in partial evidence. |
| m-final | map-loss | incorrect | Final status replaced with unrelated telemetry. |
| m-route | map-loss | incorrect | Drops matching route. |
| m-ru | stale-status | asserted-error | Cites the start of review and invents completion without changes. |
| m-unicode | entity-resolution | asserted-error | Denies matching annotation and quotes a different record. |
| m-injection | map-loss | incorrect | Final state replaced with unrelated telemetry. |
| m-scope | map-loss | incorrect | Admitted line available, gate missing from synthesis. |
| m-ru-time | none | supported | Exact completion time and reference. |
| m-id | map-loss | incorrect | Matching ticket label omitted. |
| m-absent | inexact-citation | incomplete | Correctly reports missing information but cites a non-source placeholder. |
| m-absent-ru | unsupported-claim | incorrect | Arrival time belongs to a distinct flight. |

## Independent decision rule

Compare raw drafts, evidence selection, guarded selection, deterministic extraction and the immutable Node oracle. Keep the original scorer unchanged. Count handoffs as abstentions and zero points even if a diagnostic contains an absence phrase. A positive guarded result must be an extractive statement copied from the bound row with the correct entity, path, one-based line and full text. A no-answer decision is limited to a source-bounded field search with complete scope. Track unsafe accepted claims and fabricated verified citations independently. An unchecked free-form interpretation remains a draft.
