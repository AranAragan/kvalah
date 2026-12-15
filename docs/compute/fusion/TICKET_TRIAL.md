# Bilingual routing trial

The isolated lab reserves the experiment prefix `route-043-`. A trial pairs
`cohort-1` with `perf-A-4` or `cohort-3` with `perf-B-4`. Each uses seed 39017,
limit 1 and the same pinned Qwen2.5-0.5B-Instruct checkpoint. In both arms three
logical shards start each round from the common parent. Twelve rounds of four
steps per shard at batch size eight give 144 optimizer steps. The coordinator
also trains. The numerical compatibility probe has no accepted optimizer step.

The controller prepares local, ACL-restricted profiles. Training requires
`tickets.json` with 1152 screened draws. Each training record contains a language,
an opaque group digest, a prompt and a single-letter answer. The signed stage
response commits to both the file and its tokenization. All stages check the
frozen model and the coordinator verifies three shard contributions per round.
The full training pool includes the common probe. Each optimizer shard draws
from its own disjoint groups, with four examples per language per batch.

Evaluation uses a separate local coordinator profile containing the sealed run,
its journal, an enrollment with `holdout` enabled and the private `holdout.json`
file. Only this role can read the 99 validation and test cases. Keep evaluation
inputs away from training profiles. Use the independent split index to report
test metrics separately by language. Treat an exact X followed by EOS as an
abstention. Count malformed responses and abstentions as errors. Export and
reload the adapter before accepting a score. The trial artifacts, data, device
identities and access settings stay outside this repository.

## Interrupted Windows lab sessions

Normal recovery still requires termination evidence. A debug build can be bound
at compile time to one independently captured offline transcript by its SHA-256.
The controller is trusted to acquire genuine observations over the pinned lab
connection. The digest authenticates the selected transcript within that build.
It supplies no hardware attestation. A regular build has no such pin.

The optional verifier requires matching before and after observations of the
same pool, operation, generation, ownership record and budget across a full
kernel boot. It checks monotonic uptime reset, system boot observations,
process births, current uptime and the absence of pending transfers and
settlements. A missing observation, a clock discrepancy or a changed operation
keeps custody with the original owner. Reconciliation under the authority lock
records a conservative charge through the boot boundary with the usual
idempotent receipt. No optimization step is inferred. Never edit the authority
files or reissue accepted work when an acknowledgement is lost.
