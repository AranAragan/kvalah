# Native Engine 02 laboratory path

The Desktop feature `lab-engine` is disabled by default. It affects both
the previous native preview and the separate EN path. A normal build cannot
grant consent or start these experiments. Signatures from the paired preview
do not assert an HTTPS enrollment. A private profile must already have the
Desktop marker and its operator-provisioned leaf certificate. Use the existing
marked lab pool. The engine cannot create a pool or reset its budget.

From rust, build with Rust 1.89.0 using
`cargo build --locked -p kvalah-desktop --features lab-engine`.
The operator binds the exact configuration and local certificate using
`kvalah-desktop PROFILE --engine-consent CONFIG_SHA256 LEAF_SHA256 SCOPE SECONDS`.
The configuration is local. For the existing pair.json the scope is one of
`export`, `train`, `evaluation` or `queue`. Use a new disposable profile for
each experiment. For engine02.json, `en-prefix/2` requires the approved model,
interpreter and accelerator UUID. The input is the pinned EN training-only
manifest. `--engine-prefix` runs the embedded prefix through the existing
supervisor and Governor. No raw text or evaluation data is needed.

`--engine-status` checks the current session. `--engine-stop` revokes the
selected local profile. It also works after expiry. This does not settle a
fence. Wait for the supervisor to establish quiescence. Disabling the feature
does not clear resource ownership, checkpoints or the outbox.

With a private, already enrolled source profile and five **empty** private
directories named check-1 through check-5 under a separate test root, run
`python scripts/lab/check_engine_authority.py NORMAL_EXE LAB_EXE SOURCE ROOT LOG`.
This exercises the actual CLI and compares the underlying ledger and fence.
Keep all configurations, test roots, evidence and artifacts outside Git.

## Pull a single EN partition

The source is Windows. The recipient has a fresh, isolated lab profile and no
artifacts. Establish both local identities and participant pins before use.
The closed enrollment is the externally tagged operation `en-delivery/2`
with a local `registration` object. Its endpoint and worker address are private.
It pins three distinct member fingerprints, the recipient slot (1 Windows,
2 Apple), the coordinator role, a disk quota and the exact receiving binary
digest. No path or executable name is chosen over the wire. The source has
the license, manifest, BF16 subset, prefix metadata, origin provenance and
corresponding FP16 activations. Keep those files private.

For D1/D2 use `en-serve/2` on the source and `en-pull/2` on the recipient.
After status checks, start `--engine-worker` on the Worker once and
`--engine-deliver` on the source. The Worker connects out. An independently
pinned pair of ECDSA identities signs the request, the grant bound to the
TLS exporter via the request hash, and the final receipt. The coordinator
checks the sent part ledger against the signed counts and returns the receipt
digest. All bytes are private, including the signed grant with labels.
The Worker validates the license, tensor manifest and 50 tensors, then the
input length, digest and finite FP16 values. Authorization covers only these
four objects. No training, optimizer, aggregation or disconnected GPU work
is granted. An application-scoped cache does not prove OS-level isolation.

For the opt-in recovery test use separate fresh profiles, slot 1 for
Windows or 2 for Apple. Set recovery to true on both ends. Grant
the scopes en-resume-serve/2 and en-resume-pull/2. Provision three
independently verified exports on the source only. The prefix profiles
use shard = slot − 1 and batch = 0, 1, 2. Use the same names as D1,
then prefix each of prefix.json, origin.json and x02.bin with next-
and third- respectively. The immutable order crosses an epoch in the
third batch. The Apple batch includes one repeated training group.
Run --engine-inspect before releasing the assignment to a peer.

Wire version kvalah.en.delivery/2.1 requires compatible builds.
Each signed request binds a fresh TLS session and the previous grant.
The read window is at most 1800 seconds, the chain at most 5400 seconds
within both consents. No offline execution is authorized. The first
two faults close the connection at a ledger boundary and inside the
next part. The third read uses a 40 second grant to exercise expiry
after checkpointing. The next connection has to reauthorize the same
objects. Further renewals are bounded by the job and nine children.
The first saved receipt is re-presented after a deliberate lost reply.
A fresh, signed proof must identify the same receipt and authenticated
participant. A conflicting response or unrecognized exit stops the chain.
Inspect exit.json, outcome.json and terminal.json for each leg before
considering recovery. Never manually clear state or reuse an ambiguous
profile. The completion record concerns three deliveries only.

The signed request must explicitly select `kvalah.en.window/1`. Every
binary record binds the grant, object, part and offset. A cumulative
receipt releases credit at each 32 KiB boundary, including the final short
block. At most 128 KiB of unacknowledged body data are outstanding. Each
next pull also acknowledges the previous durable part. Recovery relies on
the receiver's verified ledger. In-band probes continue during pacing
pauses and are subject to stream ordering. Independent Control latency
still requires separate observation.

For the D6 experiment only, both local source profiles opt into
`tandem: true` in the registration, leave recovery disabled and require
fresh `en-dual-serve/2` consent. Invoke
`kvalah-desktop SLOT1 --engine-deliver SLOT2` with absolute profile paths.
A single process retains the host lane through the scoped join. Its two
senders share one automatic budget and separate feedback paths. Stop is
per profile. Leave this experiment disabled pending physical verification.

### Quarantine admission

The `en-delivery/2` contract still permits exactly zero steps. After
a completed delivery, the separate `en-step/1` profile references the
locally enrolled delivery profile and its configuration digest. It requires
its own registration, role, binary pins, authority and unexpired consent
(`en-step-issue/1` on the source, `en-step-quarantine/1` on the recipient).
The same local participant must own both profiles. Private keys stay in
the original protected store. Use `--engine-inspect` for offline validation.
The existing delivery and worker entry points can only exchange a signed
one-step assignment for the original parent in quarantine. A durable
reservation prevents reissue after ambiguous termination. The final gate
denies GPU dispatch because an isolated executor with verified Stop is
unavailable. The assignment ACK does not apply an update. Preserve a
pending reservation for reconciliation.

Native optimizer acceptance requires the gradient and a recomputed chain
of B and both moments. The local four-step fit sends temporary evidence
through the private IPC channel. The signed journal holds the digests.
Legacy multi-host native fits have no authorization to transport those
additional gradients and fail before GPU dispatch. NumPy control jobs
retain the previous path. Public tests use only repository text for
framing. Keep operator traces and signed probes outside Git and CI.

The UI has its own disabled-by-default `lab-engine` feature. It asks Desktop
for session status before showing lab reports. Saved local markers do not
assert acceptance. Stop uses the existing bounded local revocation path.
To disable, stop the session, verify the actual exit and pending ownership,
then return to the standard builds and profile.

From the Rust workspace, run these private ignored tests individually with
authorized, absolute paths in the named environment variables. Keep these
paths out of hosted CI. Neither test sends bytes to a remote machine.

- Set `KVALAH_ENGINE02_APPROVED_SUBSET` to the approved BF16 subset directory.
  Run `cargo test -p kvalah-desktop --locked --features lab-engine verified_tail_reopens_at_first_missing_part -- --ignored`.
- Set `KVALAH_ENGINE02_RECOVERY_RECORDS` to the private source profile with
  the first two signed requests and grants, anchored in the local registration.
  Run `cargo test -p kvalah-desktop --locked --features lab-engine earlier_grant_cannot_cross_a_new_request -- --ignored`.

Only use the lab paths with trusted devices of one operator. A receipt proves
origin within this trust domain. It cannot attest remote hardware or prevent a
privileged peer from copying hidden states. See the private evidence for the
exact code revisions and physical coverage.

### Synchronous continuation from an accepted checkpoint

A0 `en-a0/1` still requires `parent` to be the SHA-256 of the zero buffer of the pinned FP32 parameter, not merely a digest of the same length. That first-step check is unchanged.

`en-a0-continue/2` inspects an assignment for exactly the next synchronous round. The configuration is pinned before issue, and the authority chooses the independent consent generation. The Coordinator archives its verified A0 seal in the local authority. Inspect reopens that seal and checks its signature, child digest, checkpoint digest, cohort and participant against the request. The assignment has its own live deadline of at most 120 seconds within the active consent window. Inspect checks any requested Adam moment digests against accepted state for that participant. The current A0 aggregate carries no accepted moments. Inspect reports the decision without applying the update, mixing moments or dispatching a GPU.

`--engine-inspect` prints the admission with `apply: false` and `gpu_dispatched: false`. `--engine-deliver` on this contract returns an error and does not dispatch. Delivery of weights still does not authorize training. A physical continuation needs a later window and the same Governor, consent and fencing checks as A0.

## Interrupted weight bodies

The v2.1 supervisor can spend one of the existing nine attempts on a
transport interruption inside a non-final weight part after the two planned
cuts. Each side must have a definite failed child exit, a matching terminal
record, a single-use checkpoint, no competing decision, a free delivery lock
and a valid grant. A new authenticated session must reference the preceding
grant. An incomplete receipt, an unconfirmed exit or a missing marker stops
the chain. The feature remains off by default. Keep the profile for
reconciliation after any uncertain result.

Before a new part, the sender considers the time through the following pull
in this chain, the automatic rate and the shorter of the wall and monotonic
windows. This estimate cannot guarantee network availability. It can only
yield a lease earlier. The terminal record includes bounded TCP attempts
(elapsed microseconds, dial microseconds, error kind and OS code). In-flight
counters are lower bounds at completed writes or reads. Check the receiver
ledger to establish durable bytes. Neither a checkpoint nor delivery
authorizes computation.

For the private offline negative test only, set KVALAH_ENGINE02_INTERRUPTED
to an isolated source profile with the original v2.1 fourth-leg data ACK
timeout after a third-leg renewal. Run
`cargo test --locked -p kvalah-desktop --features lab-engine interrupted_weight_witness -- --ignored`
from rust. The test replays the boundary in temporary storage. It never
resumes the original session.
