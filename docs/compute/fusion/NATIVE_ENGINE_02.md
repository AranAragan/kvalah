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
