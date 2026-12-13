# Native pair preview

This opt-in Windows path is limited to an owner and two trusted CUDA devices. It requires private disposable profiles, an interactive login on both hosts and an established, marked lab authority on each host. Reuse the same authority across jobs. Keep live profiles, enrollment files, private keys, addresses, trace files and models outside Git. Do not enable it on a public interface. The feature does not authorize additional users or enable a public inference API.

## Setup

Build the service with `cargo build --release --locked -p kvalah-desktop` in `rust` and the shell with `cargo build --release --locked` in `rust/ui`. Use the workspace package layout. The two binaries are siblings. The numerical runtime is an owner-approved CUDA environment with PyTorch, Transformers, tokenizers, safetensors and NumPy. The interpreter runs isolated and offline. Model files must match the SHA-256 allowlists in `compute/python/kvalah_compute/physical_stage.py`. The Qwen2.5 0.5B Instruct contract uses a single safetensors file. The larger contract is only the text decoder of Ministral 3 3B Instruct 2512 BF16, converted to FP16 in bounded copies. It has no image inputs.

On **each** device run the following in a trusted PowerShell session, with an absolute path to a new private directory. Exchange only the displayed leaf fingerprints using an existing authenticated channel. Check that the other fingerprint belongs to the intended device. Certificates expire after seven days.

```powershell
$tool = ".\scripts\lab\New-KvalahPairProfile.ps1"
& $tool -Action Identity -Profile $profile
```

Set the local values below. Both operators must agree on the job, seed, experiment name and limits. Use a distinct profile for each job. All network settings are supplied locally. The estimate in microseconds per layer is an input to placement. Derive it from an approved calibration and record the method. The planner evaluates every contiguous split with one transfer. No hardware-independent performance guarantee follows from the estimate.

```powershell
& $tool -Action Enroll -Profile $profile -Role $role -PeerPin $peerLeafFingerprint `
  -Endpoint $privateAddressAndPort -WorkerIPv4 $workerAddress -GpuUuid $gpuUuid `
  -Python $approvedInterpreter -Model $approvedModel -Experiment $experiment `
  -Task generate -Limit 32 -Prompt "Name the capital of France." -LayerUs $estimate
```

The coordinator listens on a single private IPv4 interface and accepts the specified worker IP. The worker dials out. When direct connections are unavailable, use the optional same-owner `pair_rendezvous` example. Build it with `cargo build --release --locked -p kvalah-transport --example pair_rendezvous`. Run it on a third approved host with three positional private IPv4 arguments in the order relay, coordinator, worker. It accepts one pair on port 47542, copies ciphertext in both directions, has no TLS keys, and stops after one session or the deadline. Use the relay address and port as the endpoint and add `-Rendezvous` to both enrollments. Do not change host firewall policies.

## Start and stop

Set `KVALAH_LAB_AUTHORITY_DIR` to the established lab authority. On the coordinator open the shell with `Kvalah.exe --profile-base <new-ui-dir> --pair-profile <profile>`. Repeat the profile option to switch between enrolled jobs. Start the worker with `kvalah-desktop.exe <profile> --pair-run` and choose Start on the coordinator. The coordinator also accepts the same CLI command. A fresh, bounded chat prompt can be provided through the shell or via UTF-8 stdin to `--pair-chat` on the coordinator. This mode is greedy only. Each prompt starts a new pair connection. Use non-sensitive prompts and assume activations may reveal input text. No step needs an SSH session.

The coordinator and worker authenticate using pinned TLS 1.3 and X25519MLKEM768. A TLS exporter identifies the session. Ephemeral Ed25519 keys sign bounded, sequenced messages. The private traces are useful for replay checks. Signatures alone do not verify numerical correctness. A cooperative peer and trusted local filesystem are required.

Use Cancel or `& $tool -Action Revoke -Profile $profile` on the local operator's profile. The owner monitor checks cancellation while waiting for the numerical process. The connection can take until its timeout to close. A lost cache requires fresh prefill. Verify group termination and settlement before another admission. An unconfirmed dispatch remains quarantined. Never delete the authority ledger to clear a quarantine.

## Workloads

* `diagnostic` runs Qwen with full FP32 logits followed by greedy token selection on the suffix. `generate` runs Ministral twice with a cache reset. Both verify resident inventories and per-layer cache sizes.
* `train`, `parallel` and `single` use the same two disjoint Qwen adapter shards and two token-weighted rounds. Single executes both shards locally with independent optimizers. The SQLite journal commits the parent, FP32 adapter, contributions and evaluation together. Reopening the same job and pins replays completed rounds. Incomplete work may require a fresh execution. A worker must have prepared its specific update before acknowledging a recovered commit.
* `quality` and `local-quality` use a synthetic routing corpus with separate validation, test and original-skill probes. Check generation separately from teacher-forced likelihood. Keep the selected seed fixed across comparison arms.
* `bulk` exercises a fixed synthetic transfer with 1 MiB chunks. Leave more than 3 GiB available on the receiving volume. The receiver verifies a resumed prefix and the final artifact. This feature cannot select arbitrary files.
* `reason` is local. The operator authorizes one file under the profile, `sources/records.txt`, with a lowercase SHA-256 digest in `records.sha256` (no spaces or newline). Use records such as `Record X-1 price @3: 17.` and `Record X-2 price @3: 28.` on separate lines. Ask `sum price for X-1,X-2 at 3`. The local model proposes a rule and IDs. The compiler must match every argument to the original request. Verify and Open source re-evaluate from authorized records. Revoke source withdraws the grant. The CLI counterparts are `--pair-proof` and `--pair-revoke`. UNKNOWN is a normal outcome. A textual claim outside the record grammar is unsupported.

In the shell, completed results are recorded sessions. Only a started job has live progress. For safety the default governor pauses or rejects computation on user activity, stale telemetry, insufficient memory or exhausted budgets. A live demonstration must account for those policies. No settings or registrations from an installed Kvalah instance are needed.
