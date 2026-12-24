# RUST-07 physical ARM64 lab

The physical Mac has Apple M1 Pro, 16 GiB of Unified Memory and an isolated Git checkout. The Windows host drives builds and tests over the user's existing SSH configuration. Keep connection details in a private environment or OpenSSH configuration. SSH uses batch authentication and checks the existing host key on every connection.

## Preparing a revision

From the Rust migration branch, run `scripts/lab/Invoke-KvalahMacLab.ps1` with PowerShell 7.4 or later. Supply `KVALAH_LAB_SSH_TARGET`, `KVALAH_LAB_WORKSPACE`, `KVALAH_LAB_RUST_BIN`, `KVALAH_LAB_NODE_BIN` and `KVALAH_LAB_PYTHON` in the local shell. Use absolute paths or `~/` paths on the Mac. If mDNS is unavailable, set `KVALAH_LAB_SSH_HOSTNAME` and `KVALAH_LAB_SSH_HOST_KEY_ALIAS` to the private address and the identity already pinned in `known_hosts`.

```powershell
$lab = './scripts/lab/Invoke-KvalahMacLab.ps1'
$run = (Get-Date -Format 'yyyyMMdd-HHmmss')
& $lab Inspect -Run $run
$revision = git rev-parse HEAD
& $lab Prepare -Run $run -Revision $revision -EngineArchive $arm64Archive -GgufFixture $publicGguf
& $lab Build -Run $run
& $lab Test -Run $run
& $lab Msrv -Run $run
& $lab Metal -Run $run
& $lab Collect -Run $run -OutputDirectory $privateEvidenceDirectory
```

`Prepare` records the original checkout status and saves its tracked changes in a private patch. It creates a detached worktree pinned to the exact commit. If the Mac lacks that commit, pass `-SourceBundle` with a Git bundle of reviewed commits and prerequisites already on the Mac. The script compares the SHA-256 across the transfer before importing Git objects. It leaves the original branch, index and working files in place.

Use `Mlx -Python $mlxPython` with an existing MLX interpreter for the runtime fingerprint and a single checked matrix operation. The runtime diagnostic also verifies that the local Fusion preflight requires a verified model.

Use `MlxTrainingPreflight -Python $mlxPython -MlxFixtureDirectory $remoteFixture` to exercise the training memory route with actual weights. Keep `bf16`, `mlx`, `conversion.provenance.json` and the `verified-copy.json` copy inventory below the dedicated lab checkout's ignored `rust/target` directory. The script uses an isolated Desktop and Coordinator profile. It verifies the official BF16 inventory and local conversion, tests malformed manifests, then exercises a policy memory cap, an exclusive ownership conflict, cancellation and cold/warm measurement. The optimizer steps use disposable adapter weights and generated maximum-context rows. The evidence records CPU/GPU policy, model and runtime identity and observed peaks.

The Metal check accepts the pinned `llama-b12651-bin-macos-arm64.tar.gz` and `stories260K.gguf`. Their SHA-256 values must be `264fd872de61679c45ad57e1e21c2a2a54e29b35734ecf3d50f24166447ab8d2` and `270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d`. The standalone RPC probe records startup separately from the managed pool. A managed run requires both workers to receive layers, generate text, transfer RPC bytes, report connection loss and release ownership. Its peers run on one Mac and use loopback.

The hosted ARM64 CPU RPC job builds the pinned llama.cpp source for ARM64
with RPC enabled and Metal, Accelerate and BLAS disabled. It records the
loopback worker startup separately from the Desktop orchestration and pins
the same small GGUF. The physical Metal check uses the official binary archive
and requires a real `MTL0` peer.

## Hosted macOS queues

The four verification workflows share two job-level queues across the repository.
Native Darwin, Workspace and Offload use one queue. FP32 parity, CPU-only RPC
and packaging use the other. Each of the six jobs retains its runner image,
required checks and independent artifacts. The packaging and self-update check
uses the macOS 15 image and stays separate from the macOS 26 checks. Other
matrix legs have per-run groups and are independently runnable.

Both groups use `queue: max`. Distinct main commits retain separate post-merge
workflow identities. The preceding topology remains reproducible with
`check_workflow_topology legacy`. The current topology is checked by a
standalone Rust program. The historical and queued MT01.3 evidence both
require all 19 original Hosted jobs. Results from the physical MacBook are
recorded separately. [GitHub job concurrency](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency)

The macOS Native job uses a 70-minute execution budget. With the previous
60-minute budget, the assigned ARM64 runner on `fbd5390` reached the pinned
Rust 1.89.0 success marker as GitHub canceled the job. The tested Desktop
build was not packaged for upload. The extra execution time is scoped to
this Native matrix row. The required commands, clean ARM64 build, artifact
and two hosted Mac queues retain their checks.

The registered 32-row UI preparation reports each provider's payload and wire
reservation requirements. Its S21 list has 105 ordered reads, at least
322,560 payload bytes and a planned wire reservation of 1,754,112 bytes. The
existing cache-qualification grant covers 12 different ordered reads and
reserves 1,135,104 bytes. Android charges that grant to its ordinary budget.
The 262,144-byte daily test ceiling belongs to the separate traffic QA path.
UI preparation does not provide an Android grant or demonstrate hardware cadence.

A partial Hosted rerun can carry a successful job into a new API record.
Preserve both records and both logs. Rust credits one logical job and records
the original execution ID and attempt only after the runner, timestamps,
checkout, steps and full log match.
To stage the CI intake document, place the raw ledger and separate checkout
observations in the evidence directory as `ci-ledger.json` and
`ci-checkouts.json`. Keep the original logs in `ci-logs/<job-id>.log` and
complete GitHub artifact API responses in `ci-artifacts/<run-id>.json`.
The external CI anchors include `artifact_inventories`, an array of
`{"run": <run-id>, "sha256": "<digest of raw API bytes>"}` entries, one per
workflow run. Preserve pagination and record the hashes separately from the CI
summary. Rust creates `ci.json` after all 19 checks pass and the completed
upload receipts agree with GitHub on run, repository, checkout, name, ID and
digest. Artifacts from failed attempts remain in the inventory.

~~~text
kvalah-desktop --memory-stage-hosted-ci-input <evidence-dir> <candidate-scope.json> <ci-anchors.json>
~~~

The `queued-rust-parity` policy checks the ordered FP32 CPU path and both new
artifacts. The numerical fixture emits raw observations for both backends.
The native comparator checks forward outputs, loss, gradients, clipped
gradients, parameters, both moments, token counts, checkpoint reload and the
Darwin footprint. The independently captured NumPy reference remains fixed.

The `queued-rust-native-build-evidence` policy checks the Rust report for the
tested release binary, archive and licenses. The Windows Native job gets
90 minutes. Run 51504661829 reached its final Compute step at 72 minutes
and stopped at the 80-minute limit. The same final block and remaining
Windows steps took 8 minutes 35 seconds in completed run 51328305022.
The roster, test deadlines, ARM64 queue and evidence checks stay as registered.

The `queued-rust-offload` policy also requires the Offload trigger paths,
unconditional Desktop IPC and comparison steps, and the Rust verdict over the
three original receipts. Hosted runs bind the receipts to the Desktop and MCP
binaries from that run. An offline review takes the runner OS from the
externally identified job and leaves the primary files untouched.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example check_offload_gates -- <evidence-dir> <commit> <Linux|macOS|Windows>
~~~

Offload’s routing fixture retains the current counting loopback producer.
The Rust reviewer checks all twenty observed routes and bridge-call counts against
the fixed roster. Current receipts must capture whether the MCP reply explicitly
reported local token calls. Historical receipts can be replayed with the pinned
executable digest. They keep missing token counts visible.

~~~text
cargo +1.89.0 run --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example check_offload_routing -- <auto.json> <commit> --binary <mcp-executable>
~~~

The `queued-rust-offload-accounting` policy runs the paired accounting,
five-arm study and frozen-plan tests in Rust. The offline command reads
sanitized receipt counters and preserves trial ordering, separate byte
representations, and the original distinction between fixtures and reported
usage. Historical Python commands remain available for differential review.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example offload_accounting -- paired <receipts.jsonl>
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example offload_accounting -- study <receipts.jsonl>
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example offload_accounting -- plan <configuration-sha256>
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example offload_accounting -- review <configuration-sha256> <receipts.jsonl>
~~~

The `queued-rust-package` policy binds the required ARM64 package hash
step to its Rust command and both artifact uploads. The command verifies the
matching DMG and ZIP against the existing checksum receipt and emits the
same source manifest with the checkout, tree and Cargo.lock digest.
The existing package build, extracted launch and updater smoke remain required.
The updater smoke keeps the copied app, update journal and relaunched Desktop
profile in a single temporary workspace. The relaunched packaged app confirms
its own update marker after the normal smoke checks. This avoids using the
operator's installed application data on a physical Mac.

The `queued-rust-fusion` policy adds Rust review of the persisted
accepted-while-drained witness. It checks the same task and payload through
both fault checkpoints, the accepted contribution in the coordinator,
the single terminal commit and the absence of another optimizer invocation.
The existing mock driver and independent FedAvg comparison keep producing
their original evidence.

The `queued-rust-mac-archive` policy also requires Rust tests for ZIP structure
and a Rust check of the package before and after native extraction. It checks
case-folded member names, Unix modes and symlinks, Mach-O architecture and
signature metadata, bundle identities and versions, and file CRCs. The macOS job retains the full package verification report with its provenance evidence.
It still runs the OS signature, DMG, extracted launch and updater checks.
The packaging driver uses the Rust verifier for ZIP structure, license bytes,
Developer ID metadata, production entitlements, renderer smoke results and the
derived JSON report. Apple platform tools perform codesign, notarization, image
and LaunchServices checks. Install Rust 1.89.0 before entering the macOS lab
window and pass an absolute prebuilt checker using
`KVALAH_CI_MAC_ZIP_RUST_BIN`. The historical Python ZIP inspector and the Node
license checker remain available for offline comparison.

The self-update smoke runs the current application update helper in a disposable
profile. The Rust checker reads the helper terminal, the launch marker, the
renderer result and the installed application before checking its signature.
Pass the same prebuilt checker as the second argument to
`node scripts/mac-update-smoke.mjs release <absolute-rust-checker>`.

~~~text
cargo +1.89.0 run --quiet --locked --release --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_macos_archive -- <zip> <version> <arm64|x64>
~~~

On Unix, add `--extracted <app-directory>` to compare an already extracted
bundle against the ZIP. The checker reads the archive and bundle without
launching an application.

Registered Storage review reconciles the Worker progress, Coordinator commit and
exact build provenance in Rust. Supply the build provenance from the candidate
record and the two reports as independently captured files. This review records
runtime authentication separately from offline signature verification.

~~~text
cargo +1.89.0 run --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example review_registered_storage -- <worker.json> <coordinator.json> <build.json> <new-report.json>
~~~

CI and Offload use the same `queued-rust-native-runtime` topology policy. It checks the policy selected by both workflows, the native route verdict, the Storage tests, macOS self-update, and both ARM64 MSRV commands. The Native job also verifies its exact Git checkout, runner architecture, compiler and lockfile in Rust. Node supplies its version and architecture for the separate historical oracle. Older checkouts keep their own topology policies.

To recheck the Native environment offline, provide the original `platform.txt`
and `toolchain.log`, the observed Node values and a checkout of the recorded
commit with the registered oracle Git object available.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_native_runtime -- <checkout> <candidate-sha> <host-triple> <platform.txt> <toolchain.log> <node-version> <node-architecture>
~~~

Hosted Native tests the signed UI receipt scope and row integrity using public
fixtures. For the separate closed score replay, set MT013_UI_STAGED_DIR to the
registered catalog directory and MT013_UI_SCORING_REFERENCE to the frozen score
reference. The replay checks 32 pages and 128 scores offline.

~~~text
cargo +1.89.0 test --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --lib short_campaign::tests::registered_ui_score_review_requires_every_scoped_page_and_exact_score -- --ignored --exact
~~~

Each protected receiver capture retains the original launch, readiness, signed
read and terminal records. The offline review uses the independently anchored
generation, read grant, parent PID, image and token digests, certificate pins
and capture digest. The read must fit between process resume and exit in the
same Windows QPC clock. Older signed records without the shared clock retain
their signature history. The complete isolation decision also requires the
broker, page seal and CUDA evidence.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example review_receiver_isolation -- <peer-receiver-observations.ndjson> <peer-receiver.der> <independent-anchor.json>
~~~

The same command reviews broker isolation with the independently anchored
broker observation, certificate and signed page seal.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example review_receiver_isolation -- --broker <broker-observations.ndjson> <broker.der> <page-seal.json> <independent-broker-anchor.json>
~~~

An offline Rust command reviews the Hosted macOS CPU RPC transcript. Provide
the seven raw files from the official artifact and a separately anchored JSON
list of `{ "name": ..., "sha256": ... }` entries. The review checks the
candidate, toolchain evidence, CPU-only configuration, both peers and the
recorded terminal receipt. It retains the Hosted loopback test scope.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example review_macos_cpu_rpc -- <primary-dir> <member-digests.json> <commit> <tree> <lockfile-sha256> <hosted-run-id>
~~~

The native local controller starts with the existing OpenSSH identity from
private MacLab settings. Inspection only collects the machine and original
checkout state, with its own timeout and immutable local output. A successful
preflight precedes preparation of a detached test worktree.

Development uses affected checks. Candidate qualification keeps six separate
MacBook results and records the actual macOS and SDK. The pre-merge gate reads
the 19 Hosted jobs and their checkout, steps and artifacts from GitHub.

| Logical Mac job | Required coverage |
| --- | --- |
| Native `aarch64-apple-darwin` | Locked build and style, workspace and feature tests, independent replay, 1.89.0 build, native binary evidence |
| Workspace `macos-26` | Desktop, Worker, Coordinator, UI, QA runner, SBOM, strict Clippy, MSRV, release and opt-in lab builds |
| Offload `macos-26` | Native formatting and tests, stdio and paired performance, Desktop Offload, shared IPC and artifact |
| Darwin ARM64 CPU RPC | Pinned CPU engine and three native Desktop processes, RPC completion, recovery and evidence |
| FP32 PyTorch and MLX parity | Pinned parity dependencies, CPU optimizer comparison and Darwin footprint |
| ARM64 packaging and self-update | macOS 15 DMG and ZIP build, extracted launch, isolated update, codesign and package hashes |

~~~text
kvalah-desktop --memory-local-mac-ci-plan <candidate-scope.json>
kvalah-desktop --memory-local-mac-ci-plan <candidate-scope.json> <git-checkout> <base-sha>
kvalah-desktop --memory-local-mac-ci-inspect <private-mac-connection.json> <new-inspection-directory>
kvalah-desktop --memory-local-mac-ci-review-format <primary-dir> <external-anchors.json>
kvalah-desktop --memory-local-mac-ci-review-topology <primary-dir> <external-anchors.json>
kvalah-desktop --memory-local-mac-ci-review-native <primary-dir> <external-anchors.json>
kvalah-desktop --memory-local-mac-ci-review-package-stop <primary-dir> <external-anchors.json>
~~~

The optional development comparison reads the exact Git objects and checks
the candidate tree against the supplied scope. Mac packaging changes select
the package and Workspace checks. Shared or unclassified changes keep all six
local checks. This selection leaves the qualification and Hosted rosters intact.

The offline review commands verify separate local steps. Their external
anchors bind the candidate and lockfile, hardware and original checkout
identity, and SHA-256 of each raw witness. Format review uses
`inspect.log`, `prepare.stdout`, `fmt-local.stdout`, `release.stdout`,
`fmt.log`, `toolchain.log` and `msrv-host.log`. Topology review uses
`inspect.log`, `prepare.stdout`, `check.stdout`, `topology.log`
and `rustc.log`. Native Memory Lab review uses the same inspection,
preparation and outcome records with `workspace-native.log` and
`workspace-native-rustc.log`. It accounts for ignored tests and reports
the individual test step. Keep enrollment settings outside the bundles.

Package-stop review uses `inspect.log`, `prepare.stdout`, `package.stdout`,
`controller.json`, `build.log`, `toolchain.log`, `resources.log` and
`recovery.stdout`. The anchors include the run and attempt identifiers. The
review binds the controller result to the monotonic sample window, computes
the observed resource limit violations and records the retained fence
alongside the later process and mount counts. It leaves that fence in place.

The Rust lockfiles use LF in new checkouts so Git settings do not change
the bytes used for candidate provenance. Older reports keep the SHA-256
of the actual file used by that run. Record the Git blob identity separately
when comparing earlier working copies with different line endings.

The `queued-rust-native-parity` policy keeps the historical oracle replay and
requires Rust to calculate the Native workspace verdict. The verifier checks
Cargo's outer harness results, the 16 original tests, all 91 raw outcomes in
both profiles, and the oracle witness for the frozen cases. The historical
oracle still runs in Node. The standalone review reads existing records and
needs no Node or Python process.

~~~text
cargo +1.89.0 run --quiet --locked --release --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example native_parity_report -- <evidence-dir> <frozen-fixture-dir>
~~~

Use the exact Git bytes of `cases.json` and `golden.json` from
`rust/tests/fixtures`. Pass the directory containing the original workspace
logs, both observation files and both oracle replay reports.

The Supervisor fixture keeps its original measured process pairs. Rust
recomputes the six B06 comparisons with the frozen 2,000 paired draws and
retains each PASS, FAIL or INCONCLUSIVE outcome. An existing Supervisor
record can be checked offline using the same program.

~~~text
cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-python --example b06_summary -- <supervisor.json>
~~~

## Physical LAN

Use the same revision for both Desktop binaries. Prepare a local copy of the pinned Windows CPU engine. Before using Metal, verify normal unified memory pressure and confirm that the Mac has no competing GPU workloads. The LAN check uses the small public GGUF fixture, a 2,048-token context and temporary profiles. It runs a short completion through the active pool's loopback entry point. Signed pairing, pool selection, cancellation and endpoint recovery use native Desktop HTTP.

```powershell
& $lab Lan -Run $run -LocalDesktop $desktopExe -LocalEngine $cpuEngineDirectory `
    -LocalLanIp $windowsLanIp -MacLanIp $macLanIp -GgufFixture $publicGguf `
    -OutputDirectory $privateEvidenceDirectory
& $lab Collect -Run $run -OutputDirectory $privateEvidenceDirectory
```

The Windows Desktop uses the physical LAN address for RPC and observes discovery over UDP. SSH controls the test Worker and carries its short-lived pairing offer. If broadcast delivery is unavailable, repeat with `-DiscoveryMode unicast` as a distinct observation. Keep both results. The test measures a port change and process restart at the current IP. IP changes and interface transitions require separate observations.

The Windows CUDA Worker can run a verified export of the same source revision with the Windows x64 Desktop binary. Use `scripts/lab/Invoke-KvalahWindowsLab.ps1` with the pinned SSH target from local configuration. `Prepare` uses a new directory below `Developer/kvalah-rust-lab` and verifies the transferred ZIP and source revision. Its payload contains `bin/kvalah-desktop.exe`, `source-revision.txt`, the necessary source files under `source`, and the pinned engine in `engines/cuda` or `engines/cpu`. `Probe` runs the pinned engine's device listing. `WorkerCommand` produces the remote command for the selected physical addresses, discovery port, and mode. `Collect` hashes the report on both devices.

`physical-lan-mixed.mjs` accepts a private JSON topology for a Windows host, one Metal or CUDA Worker, or both Workers together. The topology declares the Desktop binary, host engine directory, exact GGUF digest, context, physical addresses, and SSH arguments. Use independent runs for `smoke`, `before-token`, `in-flight`, and `multi-loss`. The last scenario requires both Workers. Retain the hardware inventory and each remote Worker report. Discovery, pairing and inference use the native data plane. The SSH channel carries process control and short-lived pairing offers.

Use the verified IPv4 address and enrolled SSH host key for each physical Worker. In the private topology, set `address` to the verified IPv4 address and pass `-o HostKeyAlias=…` in `ssh` when the enrolled host key belongs to a configured alias. The mixed runner pins `HostName` to this address and enables strict host key checking and batch mode. Keep addresses, key aliases and logs outside Git.

Start with direct, bidirectional TCP checks on all pairs before running the inference matrix. Save the TCP results, including unsuccessful samples. The physical harness bounds SSH replies at 28 seconds, shutdown at 22 seconds, engine readiness at 75 seconds, generation at 45 seconds, and authenticated rebind at 30 seconds. The Coordinator and Worker control processes have independent absolute limits of 500 and 560 seconds. The Worker still stops on control loss or a heartbeat gap.

For a separate diagnostic run, set `rpc_diagnostics` to `true`. Save the reported failure stage, engine readiness, layer placement, tunnel bytes, first reasoning and visible output, and any engine timings. The trace parser retains aggregate dispatch latency and buffer sizes when the pinned engine emits those fields. Actual GPU synchronization and per-layer execution time require backend instrumentation. A dispatch time, graph-build time or synchronization barrier count does not represent GPU execution time.

The native Rust Worker accepts an explicit `evaluation_model` configuration with a local directory, verified file digest, backend and maximum context. Use an isolated profile, a pinned Coordinator identity and the project's signed evaluation contract. The evaluation Worker rejects a simultaneous training configuration. Admission depends on fresh physical samples and the approved preflight for the assigned model, runtime and context. Work content is limited to the scoped evaluation manifest, holdout shards and applicable adapter. The local Desktop version-evaluation route uses the selected native runtime and performs both candidate and bare passes.

The controller sends a heartbeat every three seconds to each Worker. Eighteen seconds without a heartbeat, a closed control input, or the absolute session limit triggers closure of the native Desktop parent pipe. Successful teardown requires process exit and an empty ownership fence. If teardown cannot be verified, the runner keeps the disposable profile and records the cleanup failure. Use `KVALAH_RUST07_LAN_TRACE=1` for the native stages from endpoint observation to durable connected state.

For a restricted firewall test, set `WorkerCommand -PeerPorts` to the two approved TCP ports on the physical Windows Worker. The first port is used at startup and the second at the next start. Verify the exact lab executable and effective rule with the administrator. Keep the normal firewall policy and use only the approved executable, peer addresses, profile and ports. Start with a control observation before the rule and remove the temporary rule after the lab. `KVALAH_RUST07_RPC_TRACE=1` records elapsed authenticated peer checks, device discovery with tunnel counters, engine startup and engine exit status.

## Windows CUDA memory preflight

Use the verified official model and the installed CUDA Sidecar in a dedicated Desktop profile. Windows samples AC/battery, physical RAM and low-memory notification status. NVML is loaded from System32 and queried by the CUDA device UUID reported by the Sidecar. Supported physical sensors must remain current throughout preflight. Idle and game detection require the active interactive console session when those safeguards are enabled. An SSH-only process may correctly stop on unavailable interactive telemetry.

The same local Fusion memory-preflight route accepts the requested context, expert layers, rank and optimizer. Admission uses the existing Fusion training footprint and preserves RAM and VRAM reserves. The two residency probes use temporary weights, bounded optimizer steps and no dataset. CUDA allocator peaks and sampled device-wide values have separate fields. Local measurements bind the exact device, runtime and model. The coordinator's signed calibration and approval rules are applied independently.

The remote archive includes reports and hashes. It excludes the private source patch, temporary profiles, pairing credentials, engine files and models. `Collect` verifies the received archive SHA-256. To verify individual files, unpack into an empty local directory and check `SHA256SUMS.txt` against the files. Compare the recorded source commit, binary SHA-256 and original checkout integrity across runs.

Use `Bench` for the B09 CPU fixture. It runs 100 paired requests in each of the cold and warm strata with the checked-in confidence thresholds. Run it in a separate interval from builds and hardware tests. Record Desktop startup and request timing together when assessing changes to provider initialization.

## Offline MT01.3 evidence review

Build Desktop from the exact checkout with Rust 1.89 and the lab feature. Use a
separate evidence directory for each candidate. The authorized operator
registers the verifier's public DER and its separately confirmed SHA-256
in the local authority as `mt013-evidence-verifier.der` and
`mt013-evidence-verifier.sha256`. A missing or changed authority record
blocks consent and invalidates an active campaign approval. Keep evidence,
receipts and device details outside Git.

```text
cargo +1.89.0 build --manifest-path rust/Cargo.toml --locked --release -p kvalah-desktop --features memory-transfer-lab
```

```text
kvalah-desktop --memory-evidence-inspect <evidence> <anchors.json> <authority> [verifier-pin]
kvalah-desktop --memory-evidence-prepare <evidence> <anchors.json> <authority> [verifier-pin]
kvalah-desktop --memory-evidence-verify <evidence> <anchors.json> <authority> <verifier-pin>
kvalah-desktop --memory-stage-build-input <checkout> <evidence> <independent-anchors.json>
kvalah-desktop --memory-traffic-source-pins <native-capture>
kvalah-desktop --memory-stage-qualification-traffic <native-capture> --derive-witnesses <independent-anchors.json> <traffic-source-pins.json> <authority>
kvalah-desktop --memory-stage-qualification-traffic <native-capture> <evidence> <independent-anchors.json> <traffic-source-pins.json> <authority>
kvalah-desktop --memory-stage-quality-input <native-[0]-capture> <catalog> <evidence> <independent-anchors.json> <closed-reference-dir>
kvalah-desktop --memory-replay-warm-evidence <archived-attempt-directory>
kvalah-desktop --memory-review-preconnect-stop <archived-probe-sources> <external-anchors.json>
kvalah-desktop --memory-review-stop-readmission <stopped-capture> <stopped-anchors.json> <next-capture> <next-anchors.json> <stop-ack-dir> <stop-ack-anchors.json> [new-READMISSION-SOURCES.json]
kvalah-desktop --memory-review-native-capture <capture> <external-anchors.json> [accepted-receipt.json]
kvalah-desktop --memory-stage-isolation-input <evidence> <anchors.json> <closed-reference-dir>
kvalah-desktop --memory-hosted-ci-roster
kvalah-desktop --memory-collect-hosted-ci <scope.json> <raw-github-directory> <new-ledger.json>
kvalah-desktop --memory-capture-hosted-workflows <repo> <commit> <tree> <evidence>/ci-workflows.json
kvalah-desktop --memory-review-hosted-workflows <ci-workflows.json> <commit> <tree>
kvalah-desktop --memory-review-hosted-ci <ledger.json> <checkout-observations.json> <external-anchors.json> [raw-log-dir] [raw-artifact-dir] [ci-workflows.json]
kvalah-desktop --memory-quota-calibration
kvalah-desktop --memory-quota-calibration <new-private-snapshot-dir>
kvalah-desktop --memory-review-quota-calibration <snapshot-dir> <external-anchors.json>
kvalah-desktop --memory-ui-timing-bound <accepted-receipt.json> <anchors.json>
kvalah-desktop --memory-check-ui-qualification <addendum.json> <expected-sha256> <rows.json> <bank.json> <catalog.json> <reference.json> <fragments>
kvalah-desktop --memory-stage-ui-qualification <addendum.json> <expected-sha256> <rows.json> <bank.json> <catalog.json> <reference.json> <fragments> <new-input-directory>
kvalah-desktop --memory-verify-android-wire <signed-outcome.json> <anchors.json>
kvalah-desktop --memory-verify-cuda-denials <accepted-receipt.json> <anchors.json>
kvalah-desktop --memory-verify-cuda-supervisor <CUDA-LAUNCHER-DIAGNOSTICS.log> <accepted-receipt.json> <external-anchors.json>
kvalah-desktop --memory-verify-qualification-scores <accepted-receipt.json> <anchors.json> <closed-reference.json> [frozen-page-catalog.json]
kvalah-desktop --memory-verify-campaign-scores <accepted-receipt.json> <anchors.json> <closed-reference.json> <frozen-page-catalog.json> <CUDA-PREDICTIONS.json>
kvalah-desktop --memory-review-campaign-traffic <native-capture> <traffic-anchors.json>
kvalah-desktop --memory-review-ui-presentation <presentmon-v2.csv> <external-anchors.json>
kvalah-desktop --memory-campaign-wire-plan <protocol.json> <frozen-rows.json> <bank.json> <page-catalog.json>
kvalah-desktop --memory-campaign-pairs <verified-measurements.json> <expected-sha256>
kvalah-desktop --memory-archive-create <evidence> <expected-files.json> <new-archive.zip>
kvalah-desktop --memory-archive-verify <archive.zip> <expected-files.json> <expected-sha256> [empty-output-path]
```

Inspection reports checks on each of the ten documents and verifies the
qualification's signed transport, CUDA consumption and frozen scores using
the reference in the authority directory. Preparation writes an exclusive,
schema 2 index for independent review. Preserve an existing index if its
inventory differs. The unsigned request binds that exact index, commit, tree,
Desktop, helper and registered protocol. Verification checks the reviewed
inventory and approval against the independently supplied certificate pin.
The isolation stage derives `isolation.json` from the same traffic receipts
and the pinned scope in `build.json`. Keep each provider's receiver journal
and DER certificate, the broker journal and the CUDA launcher journal beside
that evidence. The native stage checks the actual first 3,072-byte reads,
their source and their Job lifetimes before writing the five-process summary.
It records the hashes of those observations. Inspection reproduces that
summary from the original records.
All three commands keep the execution decision separate. The `ci.json` source
also binds the exact SHA and tree and the SHA-256 values of `ci-ledger.json`
and `ci-checkouts.json` in its `primary` object. Copy the original logs for
credited jobs to `ci-logs/<job-id>.log`. Native review checks independently
recorded checkout metadata, the latest recorded attempt, the required steps
and the checkout line, log digest and required artifact upload receipts. Keep the original GitHub
logs, workflow attempt records and uploaded artifacts for independent review.
The inspection's `inputs` matrix counts a source only after its document
and the primary checks used by preparation succeed. The document-only counts
are still available in `documents`. The matrix includes the evidence digest
when a document could be read, the observed blockers and the next action.
Stage the exact build files as `build-primary/msi-desktop.exe`,
`msi-helper.exe`, `rog-desktop.exe`, `mac-desktop` and `s21.apk` in the
private evidence directory. The native command hashes those files, checks
the ARM64 image inside the APK against the S21 readiness image pin, and
follows the candidate Git objects to `rust/Cargo.lock`. The build document
is written last. Inspection and static admission repeat the comparison
against the independent anchors before current observations are collected.
The `queued-rust-fusion-shard` policy keeps the 19 logical Hosted jobs and
requires the native shard smoke in Compute CPU integration. Its original log
must contain the invocation with an empty PATH, the observed commit and tree
and one result for the registered fixture. The CPU evidence archive includes
the reducer and stream reports. Historical logs retain the original Node
step and its original upload receipt. A log that claims both reducer paths
cannot support either.
The `queued-rust-quality-fixtures` policy keeps the same 19 Hosted checks.
The public workspace test step excludes the two archived quality replays
by their full test names. Run them separately with the original sealed
materials in `MT013_ARCHIVED_QUALITY` and `MT013_ARCHIVED_QUALITY_STAGE`.
Keep the results tied to the build used for the replay. Offline verification
of earlier workflow blobs uses the policy recorded in those blobs.

Capture the four workflow blobs for the candidate before collecting the
short-lived device observations. The native proof follows the commit's root
tree to `.github/workflows`, then recomputes every blob ID and SHA-256.
Bind the proof's digest in `workflow_sources_sha256` in the independent CI
anchors. For the Rust shard step, staging and admission verify this proof
and compare the checked workflow with the actual job steps. The archived
Node step retains its original CI contract.
The Rust roster is shared by collection and review. Collection uses a scope
with `repository`, `commit`, `tree` and an `event` of `pull_request` or `push`.
Preserve the Git Data commit response in `github-commit.json`, the Actions run
list in `github-runs.json`, the Actions jobs response with `filter=all` in
`jobs/<run-id>.json` and raw checkout logs in `logs/<job-id>.log`.
Keep every response page from the candidate. Lists accept a single response
or the JSON array of pages from `gh api --paginate --slurp`. Rust checks
the response counts, run identity and all recorded attempts. The independent
checkout observations and the signed index have their own sources.
For a failed or cancelled job, keep the original GitHub check-run annotations
as `check-run-<check-run-id>-annotations.json` beside the commit response.
Keep the direct response array or all response pages from `--paginate --slurp`.
The collector takes the ID from the job's check-run URL for the same repository.
It records failure to acquire a runner only with an unassigned job and zero
steps. It records an execution timeout only with an assigned runner, a primary
job log and a cancelled step. Each diagnosis carries the attempt and the
annotation digest. Missing or conflicting annotations leave the cause open.

Keep the first native `mt01-stop-ack-<generation>.json` and
`mt01-stop-clock-<generation>.json` together. The second file binds the
command ingress and the observation after the original ACK was persisted on
Windows QPC. Replay returns the original time when the record exists. A
missing first record stays missing. The receiver records its request flush
and actual header and body reads on the same clock. These files still
require the phase, terminal outcome, settlement, release and readmission
witnesses for Stop acceptance.

The protected fragment receiver uses a dedicated native Desktop worker as the
parent of the AppContainer helper. It rechecks the enrolled generation, recipe
and consumed marker, then holds the pinned helper image through process creation.
The helper receives the three named standard streams of the encrypted relay by
an explicit Windows handle list. The broker and CUDA still use no inherited
streams. The Desktop keeps the existing reservation, relay, Stop and ownership
fence until the owned Job and both relay pumps have ended. The archived Python
process wrapper remains available for reproducing historical observations.

The pre-connection Stop review reads immutable copies and independently pinned
digests for native acknowledgements, receiver readiness, release, and denied
replay. With both historical ledger snapshots it can also reconcile the zero-wire
settlement for that exact generation while reporting unrelated later entries.
An authenticated wait for the first response byte requires its own evidence.
For the separate before-owner Stop generation, use an enrolled, disposable
one-question profile with `--memory-short-run --native-capture --stop-before-owner`.
Start without listeners for this probe. When the native Governor reports
`mt013-before-owner-waiting`, issue the original `--memory-stop` for that
generation. The probe exits before transfer or scoring. If the Governor
grants a share before Stop, the probe records a refusal. Review requires the
observed wait and revocation, the unchanged idle fence, and the failed root's
verified exit and Job drain.

A capture with an unconfirmed Job can retain an independently anchored prefix
of complete diagnostic records. A matched TCP result, a supervised flush of the
first authenticated fragment request, or an observed CUDA spawn establishes
dispatch before cleanup is known. The fragment observation binds the provider,
generation, run, receiver PID and QPC ordering. A connection intent alone leaves
dispatch unknown. Acceptance still requires the verified terminal and confirmed
Job drain.
The anchored diagnostic stream preserves the first typed native failure and
other failure observations, each with its original line digest. Foreign or
out-of-order records count as conflicts. A receipt cannot close a capture
whose primary diagnostics contain a terminal failure or conflicting record.
The first protected G response logs the initial read, the byte count on
interruption, and any completed body. The receiver supervisor checks the
event order and its QPC bounds. These counts measure application bytes.
TLS traffic remains in the transport ledger.
For a captured one-row Stop qualification, the isolated numerical adapter
reports the first model tensor and the first computation, along with their
ends. The existing Rust observer records the scoped worker’s PID and both
worker and native observation times on Windows QPC. Loading and executing
Stop rows require the original capture, an isolated launch, and observed
entry and end around the original Stop ingress. Missing end evidence leaves
the phase unconfirmed. No extra GPU synchronization or scoring row is added.

The Windows `MT01 laboratory feature contracts` step collects
`mt01-fragment-job-drain.log` from the Rust tests for an empty Job and
signalled root, an observation later than the original deadline, and
unexpected membership. These cases correspond to the historical
`test_launch_fragment.py` checks and exercise the same drain routine
as the protected receiver. The offline CI verifier reads the command from
the candidate's Git workflow object and requires all three outcomes in the
Windows job log. The historical workflow and log remain verifiable against
their exact checkout.

For a full arm, the native CUDA observer captures the original
`CUDA-PREDICTIONS.json` after observing the empty Job and checking the
output digest in the terminal. The offline score check replays every signed
row against the frozen catalog, the closed scores and the captured output.
This proves score and choice reproduction. Campaign credit also requires
the admission, participation, release and comparable timing evidence.
The full-arm traffic review uses the accepted CUDA receipt, sealed broker
pages and the original receiver bodies and signed G/X transcripts. Its
independent anchors bind the receipt, broker certificate digest, cache
capacity, and each provider's pin, run, exporter binding and transcript digest.
The replay checks that a cache reference cites the original G in that session
and reports read counts, repeated payload and applied positions per provider.
Keep quota settlement and provider-side wire measurements alongside this
review for the final traffic criterion.
For the three-question qualification use the native capture. The traffic
source pins name `launch_sha256`, `compute_release_sha256`, `idle_sha256`,
the `owner` terminal and quiescence digests and the MSI `quota` reservation
and per-role settlement digests.
`--memory-traffic-source-pins` prints the observed hashes for independent
comparison. The
child records `traffic-compute-release.json` after the CUDA Job drains and
its compute permit settles and releases. The parent records `traffic-idle.json`
after its own Job drains, while the authority confirms the same released
generation has no owner, pending budget or recovery fence.
The staging command replays the original quota writes and the three signed
provider journals. It binds receiver drain, completed CUDA page use, terminal
and release to one QPC clock. Receiver drain bounds completion of authenticated
G/X. The signed CUDA row bounds completed use of its sealed page.
`--derive-witnesses` reports the two derived digests for comparison by the
independent reviewer. Staging requires the matching independent digests and
verifies the closed scores and page bodies before it publishes `traffic.json`
with the original journals and objects. Keep the native capture for replay.
The paired review lists all 16 planned arms and every supplied attempt.
Repeated measurements remain visible as attempts. Each planned arm can count
at most once, and a repeated arm leaves its pair without credit. An arm
with no observed attempt has no measured timing.

Native capture anchors may include `owner_stages` with
`terminal_sha256`, `quiescent_sha256`, `settled_sha256` and
`release_sha256`. Provide the digests of the corresponding original
`owner-*.json` files bound to the exact launch request. A verified drain remains visible
when later reconciliation has an unknown outcome. Settlement and release
appear only when their own milestones are present.
The supervisor saves the observed terminal and Job drain before quota
reconciliation. It records release after the resource lock is released.
The protected transfer writes `transfer-primary/transfer-admission.json`
after acquiring the native transfer owner and committing its quota reservation.
Set `transfer_admission_sha256` in the external capture anchors to verify that
observation. Rust binds it to the exact launch request and replays the original
reservation write.
The transfer owner records `transfer-primary/transfer-release.json` after
settling the transfer lease and releasing its resource lock. Supply an
independent `transfer_release_sha256` with the admission pin to verify its
generation, process and QPC. The offline capture reports this MSI transfer
milestone separately from the worker Job, provider release and campaign result.
Use the Stop readmission review to relate one original persisted ACK and
verified owner release to the successor's independently pinned transfer
reservation. It checks both grants on the same MSI identity and Desktop
image, a new ownership generation, and the observed order on Windows QPC.
An accepted receipt or a successful previous terminal conflicts with a
cancelled run.
For either network response phase, the readmission check also requires the
observed receiver interruption, the previous transfer release and the outer
Job drain before the next owner's reservation. These are separate observations
on the MSI clock.
Before ownership, the waiter records the unchanged idle fence and the
supervisor confirms the failed root has drained. The next reservation
must follow that drain and advance the fence generation.
For each registered phase, write `READMISSION-SOURCES.json` into
`stop-captures/<stopped-generation>` using the optional readmission command
output. Keep the successor under its own generation in `stop-captures`.
The independent Stop anchor records the manifest digest as
`readmission_sha256`. Intake recomputes the attempt's `readmission` report
from both original captures and the first persisted Stop ACK.
Phase-specific evidence and remote cleanup have separate contracts.

Native capture review recognizes the registered 32-question UI qualification
through the same selection and receipt format as the launcher. It checks the
frozen input, protocol and signed row order. A successful UI qualification
capture records protected dispatch with `full_run_started=false`. The UI
latency and presentation evidence have their own verifier.

The static checks run before local campaign consent. The independent
`qualityProbe` anchors bind the current `qualification` receipt and frame key
and the `archive` digests for labels, exactlocal and exactresume. The
corresponding `quality_probe` in the build must match. Put the original target,
labels, both prediction sets and both NDJSON routes in `quality-controls`
under the closed reference directory. The six names are
`quality-target.json`, `quality-labels.json`,
`quality-exactlocal-predictions.json`, `quality-exactlocal-route.ndjson`,
`quality-exactresume-predictions.json` and `quality-exactresume-route.ndjson`.
The staging command checks the signed [0] against the frozen catalog and
its four closed scores. It derives the comparison controls from the archived
scores and checks each archived page against the registered catalog.
The published quality input retains `QUALITY_GAIN_NOT_DEMONSTRATED`.
Keep the closed inputs in the verifier's directory.

For a protected short run with native capture, the CUDA launcher records the
observed AppContainer token, approved image, process I/O and empty Job.
Desktop checks those observations against the signed score stream before
accepting results. The offline verifier takes independently pinned receipt
and diagnostics digests and the expected launcher PID, sandboxed image,
AppContainer SID digest and CPU limit. Keep the original launcher stream
alongside the signed receipt.

After native campaign consent, obtain the scope with
`kvalah-desktop <profile> --memory-campaign-observation-request`. Place the
four original signed envelopes in the disposable profile as
`readiness-msi.json`, `readiness-rog.json`, `readiness-mac.json` and
`readiness-s21.json`. Use
`kvalah-desktop <profile> --memory-campaign-assemble-readiness` to check and
publish the readiness file. Each observation must be at most 5,000 ms old.
The native authority rechecks the bundle at the execution boundary.
The campaign and registered UI start paths compare the bundle's signed S21
envelope with the current observation retrieved over the enrolled USB channel.
The comparison precedes claiming either one-shot start.
Before a start token has been issued, a waiting handset can take a fresh
observation for the same generation. Use
`kvalah-desktop <profile> --memory-campaign-phone-refresh` for a campaign,
or `--memory-ui-qualification-phone-refresh` for the registered UI scope.
The command acknowledges a queued USB request. Read the resulting signed
observation and independently verify it with the other three current
observations. The service keeps the original generation, rereads local
telemetry and available quota, and signs with the original measurement time.
Refresh consumes no extra slot and does not open a listener.

For a full campaign, the native parent and its owned launcher require the
issued S21 start record and the listener confirmation for the same route,
generation, approval and current readiness. The ordinary grant-proof
inspection is available before issuing the USB command. The campaign capture
retains the two exact records. Provide their independently recorded SHA-256
values in the capture anchors under `phone_launch` with keys `issued_sha256`
and `listener_sha256`. The listener observation records handset readiness.
MSI dispatch still requires its own observed TCP or CUDA event.
After transfer preparation the launcher checks the same readiness bytes and
approval again before claiming a transfer owner. It then records the native
admission decision in `transfer-primary/campaign-admission.json` immediately
before receiver launch. The record binds the generation, index, signed
readiness digest, checked time and original freshness deadline. Its
`FULL_RUN_ALLOWED=true` applies to that recorded check. The capture uses
actual TCP or CUDA observations to establish a subsequent dispatch. When the
boundary check fails after reservation, the launcher settles each unused
reservation with its original zero-wire outcome.


The Windows Workspace build with `mt013-ui-qa` provides the isolated
`--mt013-ui-calibrate <new-absolute-qa-directory>` operation for before-load
calibration. It opens a disposable Dioxus window without requesting focus.
Its input commands address only the scoped WebView controls. Each accepted
event records the Dioxus handler and mount callback, then independently
checks the event-specific marker in the visible Windows desktop output.
The sampler reads only the marker pixels in the current process's window
and stores the matching marker and DXGI QPC update time. A covered or
unconfirmed marker refuses calibration. [Windows frame timing contract](https://learn.microsoft.com/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info)

The output includes the original `CLOCK.json` and `EVENTS.ndjson` even when an
attempt stops after the first action. A successful observation reports
`CALIBRATION.json` after the display observer has ended. Use the Desktop
`--memory-review-dioxus-calibration <report> <events> <anchors>` command with
external SHA-256 values, the observed PID and QPC frequency. Calibration
does not grant UI evidence credit. Signed scoring intervals and the separate
Stop from a live QA window are required for qualification.

The Windows lab requests NVML telemetry from an owned sensor process. Its
preparation covers driver loading and device lookup. Every requested sample has
a separate two-second freshness bound within the original consent deadline.
The supervisor observes revocation while awaiting a reply and proves the
sensor Job empty on release.

Use `kvalah-desktop <profile> --memory-short-run --native-capture` to
qualify a permitted short grant and keep its primary records. The native
campaign command records the same signed frame stream, sealed pages and
provider transcripts in the generation's capture directory. Each confirmed
receiver's wire transcript, certificate, signed process witness and Job records
are saved before the next receiver or the broker runs. Page bodies and the
signed page proof are captured at assembly. The campaign runs the
frozen number of steps through the existing Governor and closes after the
signed terminal frame. If the caller loses the response, inspect the stored
receipt with the result command for the same grant. Once the authority
publishes its accepted result, native capture copies the exact bytes into
`ACCEPTED-RECEIPT.json`. With the same grant still valid, the result
command accepts `--archive-receipt` to recover this copy without launching
anything. The offline capture checker reads the copy when an external
receipt digest is supplied. A controller with the
generation from its own run uses the guarded Stop form below. Replayed Stop
returns the first durable acknowledgement when that record is available.

```text
kvalah-desktop <profile> --memory-stop <generation>
```

Stop intake reads the original `mt01-stop-ack-<generation>.json` for each
registered phase from `stop-acks`. The build and independently supplied
anchors bind the file digests to the generation, configuration and consent.
For `before-first-byte` and `partial-frame`, preserve the native launch
request, supervisor record and its streams under `stop-captures/<generation>`.
The corresponding ACK anchor also identifies the provider, receiver run, PID
and externally checked digests of the launch request and supervisor record.
The Stop ingress on the same MSI QPC clock must follow the measured trigger
and precede the actual response interruption. The milliseconds in the Stop
row come from the supervisor's original trigger record.
The MSI campaign phone token uses signature domain
`KVALAH/MT013/mobile-start/2` and carries the remaining freshness of all
four observations. The earliest five-second freshness bound or earlier
participant expiry controls when Android can open the listener. Android
checks the bound after consuming the one-shot marker and immediately before
bind. The ongoing listener and transfer retain their separate consent deadline.
The old token can appear in historical records while the live Android path
requires the current domain.

The first persisted ingress and acknowledgement times must match the Stop
row. Trigger, terminal state, settlement and release require their own
observations.

Capture raw offline Git evidence for both registered baselines with
`kvalah-desktop --memory-capture-compatibility-ancestry <repo> <commit> <tree> <evidence>/compatibility-ancestry.json`.
On the review machine use
`kvalah-desktop --memory-review-compatibility-ancestry <file> <commit> <tree>`.
The compatibility document binds the resulting `ancestry_sha256` under the
review index. Both admission paths follow the archived commit objects to the
registered MT and Native Engine trees. Review needs neither Git nor network
access. This checks ancestry. Platform execution and closed fixture results
retain their own evidence.

The closed fragment regression is available as
`kvalah-memory-lab verify-fragment-fixture <fp16> <external-sha256> <new-private-cache>`.
Run the release binary against the original fragment and a separately
corrupted copy with the same independently pinned digest. The original
exercises the on-disk store, retry and corruption check. An input with the
wrong digest is refused before the cache directory is created.
Keep the original as `compatibility-fragment.fp16` and the release binary's
output as `compatibility-fixture.json` in the private evidence directory. The
external capture anchors carry `compatibilityFragmentSha256`. The indexed
build document binds that same value in `compatibility_fragment_sha256`.
The compatibility document binds the original and the replay output in
`fixture.fragment_sha256` and `fixture.replay_sha256`. Native intake checks the
content in a fresh temporary cache before accepting the verified compatibility
input. The same replay runs during static campaign admission.

The quota calibration exercises the ledger with an isolated clock and
disposable files. The optional output directory retains eight primary ledger
snapshots and `TRANSITIONS.json` with the observed operation order, local dates
and before/after digests. The review command checks the raw ledgers against
external pins and verifies the journal when the anchors include
`journal_sha256`. Evidence from this isolated fixture contributes zero
physical quota credit. The wire
account on Android evaluates reservations, day changes and settlement in the
packaged Rust process. The service supplies its local date and the exact
previous journal bytes, then persists a successful transition with AtomicFile.
The 262,144-byte QA ceiling shares the ordinary daily debit. An unknown
meter retains the full reserved charge.

```text
kvalah-desktop --memory-verify-android-quota <session-outcome.json> <independent-anchors.json>
```

The Android service retains the original and read-back ledger bytes for the
reservation and settlement. The start record must persist before launching
the listener. The offline verifier replays the same Rust account transitions,
including a day change with a live reservation. Its anchors pin the raw
outcome digest and quota class. The optional `wire` anchors identify the
enrolled signer, transfer run, grant subject and reservation. They may also
pin the exporter binding obtained from the original G/X transcript. With
those anchors the verifier checks the separately signed transport receipt. A
missing settlement stays unresolved, and a committed charge with an unknown
meter retains its full reservation.

On the registered cache qualification profile, use
`kvalah-desktop <profile> --memory-short-phone-status` to inspect the visible,
unlocked enrolled S21. After local consent is armed, use
`kvalah-desktop <profile> --memory-short-phone-qualify` to submit the one
cache qualification. Desktop checks the accepted `[0]` predecessor, remaining
quota, Governor, isolation and Android images before writing the durable
submission marker. Use the status command to confirm the listener for that
run before starting the existing protected `[1,2,3]` operation. If the command
response is lost, use status on the same profile. A terminal response saves
the original Android bytes as `mt013-s21-outcome-<generation>.json` and
checks the wire signature against the pinned grant. Keep this recording with
the corresponding transport and quota evidence.

During a cache qualification the ROG and MacBook providers retain
`mt013-quota-reserved.json`, `mt013-quota-settled.json` and
`mt013-quota-witness.json` in their disposable profiles. The provider's
enrolled identity signs both raw digests and the binding of its actual TLS
session. MSI records the aggregate reservation and each settlement in
`transfer-primary` when native capture is enabled. Keep the local provider
meters and the MSI receiver meters in their respective directions.
MSI replay also checks that each ledger write carries forward the preceding
scoped reservations and settlements under the registered day rollover.
Independent operations from other profiles can appear between these writes.
The current MSI capture records QPC observations after the durable reservation,
after each confirmed receiver Job drain and after each durable settlement.
The verifier checks their order across providers. A zero-wire settlement for
a receiver that never started carries a settlement timestamp.

```text
kvalah-desktop --memory-review-provider-quota <provider-profile> <external-anchors.json> <primary-transport-dir>
```

The anchors identify the candidate, provider scope, reservation, policy
ceiling and signed transcript digest. Rust replays both locally dated host
ledger writes, verifies the provider signature and matches the
binding against the original signed G/X sequence and fragment bodies.
For an incomplete transfer, supply neither a transcript digest nor a
transport directory. The report then covers only the confirmed local
ledger and provider signature.

Both `inspect` and native admission check `quota.json` against the original
files under `quota-primary`. Keep the pinned calibration in `calibration`,
the MSI batch and peer settlements in `msi`, and each desktop provider's
records in `rog` and `mac`. The `s21-outcome.json` member keeps the exact
Android bytes. The release intake requires one matching signed short
transfer across the four devices and separate calibrated carried balances.

Keep the JSON output of each provider's `--cache-fragment-check` as
`mt013-quota-preflight.json` in that provider's evidence directory. Run
`--memory-quota-calibration` with the candidate Desktop executable and write
its original output files to `quota-primary/calibration`. With these
records in place, run the offline collector.

```text
kvalah-desktop --memory-collect-qualification-quota <evidence-dir> <independent-anchors.json> <closed-reference-dir>
```

The collector checks the traffic and isolation sources before assembling
`quota.json`. It pins the original calibration executable and checks both
provider preflights against their persisted reservations. The admission
path repeats those checks from the primary files.

The campaign wire
plan derives the reservation before each frozen
arm and the sum across the registered design. Compare each reservation with
the live owner's remaining limit before requesting consent. Settlement uses
actual transport bytes. The UI timing command derives a scheduling bound
from a previously signed scoring receipt. It also reports how many consecutive
250 ms ticks fit for any single phase of the grid with zero input and render
delay. This ideal count describes the signed intervals in the receipt.
The UI plan check re-derives only
the registered subset and checks its page digests and planned network bounds
before any new measurement. Staging writes the selected row bytes, the
scoped page catalog and the exact cold read sequence for each participant.
Rust checks their registered digests and publishes INPUTS.json last in a
fresh directory. The manifest describes the frozen input and projected wire
allowances. The native scorer binding checks the exact registered source
indices, row identities, page digests and byte counts against the scoped
catalog. This binding has its own format version. The short and full
campaigns retain their existing bindings. The UI read grant binds the
registered addendum, one provider and its exact ordered cold reads. It can
be consumed by the protected broker with the scoped catalog. Windows and
macOS read providers use the existing host authority with
`mt01-ui-qualification-read-v1` permissions. A QA APK built with
`-RegisteredUiReads` exposes its own local consent. The Android listener
limits that grant to the registered 105 reads and 1,754,112 wire bytes, and
records consumption before opening its listener. Application Stop and
revocation use the existing service controls. The MSI one-attempt launcher
and real UI measurements are prerequisites for qualification. The offline
score verification command requires the
registered `ui-catalog.json` for this selection and checks all 32 source pages
and 128 CUDA scores against the closed reference.

The Windows UI profile uses `--memory-ui-qualification-consent` with
`mt01-score-ui-qualification-v1` permission and the existing host authority.
The profile must contain the original addendum as `ui-registration.json`
and the scoped catalog as `ui-catalog.json`.
`--memory-ui-qualification-preflight` checks planned reservations without
opening a provider connection or scoring a page.
`--memory-ui-qualification-phone-status` reads the current S21 USB status
through the enrolled ADB server and checks the installed image and screen.
An armed consent and a listener for the selected run are separate states.
The profile's `ui-observer.exe` must be the release Workspace image with
`mt013-ui-qa` enabled and the exact observer digest bound in the route.
`--memory-ui-qualification-observe-window` gives it an owned Windows Job
with the active CPU cap and uses a new capture directory for the current
generation. It keeps one QA window for all four periods. The observer waits
for a scoped scoring grid after the two baseline windows.
`--memory-ui-qualification-phone-prepare` rechecks the original baseline
events and the live observer's PID, process birth and image before asking
the app for a readiness observation. The app still requires its local
single-use UI consent. This command can submit preparation once. It never
opens a product listener.

The UI route can bind readiness to its enrolled source and images by including
`ui_readiness` with `candidate` (`commit`, `tree`, `helper`, `observer`),
the three `providers` image digests and the `android_apk` digest. Use
`--memory-ui-qualification-observation-request` to verify the installed
phone build and obtain the scope before collecting short-lived readings.
The scope commits to the addendum, subset, catalog, route and local consent.
The MSI signs its observation with `--memory-ui-qualification-observe`.
Windows and ARM64 macOS providers support
`--cache-ui-qualification-readiness <scope> <expires-unix-ms>` with their
own host-anchored UI read grants.

`--memory-ui-qualification-review-readiness` checks four signed
`ui-readiness-<role>.json` envelopes against the route, exact wire
reservations and the five-second freshness window. It produces a read-only
review. The handset's `prepare-ui` operation consumes its in-memory consent
slot and returns a signed observation before opening a listener. The
`start-ui` operation verifies the UI-specific MSI signature and observation
deadline again inside the native endpoint. It consumes the persisted
qualification marker before opening the listener.

`--memory-ui-qualification-run` uses the verified Workspace observer,
checks the installed Android images and requests the UI-only token using
four current observations. It persists the registered attempt against the
existing host authority before submitting the token over authorized USB.
Its protected child rechecks readiness, reads the scoped fragments and uses
the existing AppContainer and Governor. The observer and protected work
share the enrolled CPU allowance. The scorer sets a single QPC grid before
its first question, after paying the loading debt. It requests row permits
up to 8 ms before each 250 ms input tick and refuses a missed slot. Only
the signed scoring intervals and measured compositor trace can establish
overlap. After the scoring Job drains and the receipt is committed, the
supervisor gives the same Workspace window its recovery period.
`--memory-ui-qualification-result` replays the accepted scoring receipt
without dispatching another session.

Exercise Stop in a separate authorized `score-short` profile for `[0]`.
The profile must bind the same Workspace observer in its immutable route.
Use `--memory-short-ui-stop-observe` to open the disposable Stop window,
then use the existing supervised short launcher for that profile. The
protected scorer emits its ready frame after model loading and waits
for the first row permit. The frame triggers the control in the QA
WebView, and the real Dioxus handler relays the command to native Stop.
Use separate trials with measured triggers for Stop during loading
and during scoring.

The evidence review checks `ui-cuda-accepted.json` against the independent
`ui_work` anchor in the build and the scoped catalog. It derives the 32
scoring intervals from the signed frames on the MSI monotonic clock and
compares all 128 values against the closed reference. The UI capture binds
its window PID, session, generation and QPC epoch to those intervals.
The gate also requires `ui-window-trace.json` and the independent
`ui_work.display` anchor for the observer image, trace digest, session,
QPC frequency and clock error. It reconstructs the 32 input-to-display
sequences in each of the four windows from the DOM and matching DXGI
marker observations. Missing or repeated markers, altered event times,
foreign windows and summaries without the original trace are refused.
For the separate Stop it also checks the primary files in `ui-stop`
against `ui_work.stop`. These bind the window and trigger, the real
UI request, native relay and original ACK, and the supervisor's
terminal, quiescence, settlement and release observations.
Presentation evidence is a separate stream. For PresentMon 2.6.1, a scoped
display identity includes the swap chain, VidPn source and layer. A
presented frame also needs an unambiguous identifier to join to the UI
action.

The protected Desktop starts the page broker in its pre-provisioned
AppContainer. It checks the pinned image and token, supplies zero inherited
handles, and waits for the one-process Job to drain. The broker publishes
the signed page proof from its isolated directory. A failed broker also
records its observed phase and process ID for the host supervisor.
The protected CUDA worker uses the same native AppContainer controls. The
Rust supervisor advances its event files through the existing Governor and
compares the signed read with the kernel's process I/O counters. The
numerical process and Windows observer use the same QPC timeline for read
and execution intervals. Job exit, drain and the signed terminal remain
necessary for publication.

For UI presentation, retain the original scoped PresentMon 2.6.1 CSV with
QPC and display metadata. Review it with independently checked CSV SHA-256,
application name, renderer PID and the swap chain associated with the test
window. Keep dropped observations in the raw CSV. Correlate each usable
PresentId with the DOM event for that window and the protected scoring interval.

The pair calculation reads measurements with a digest supplied by the
independent reviewer. It preserves refused and missing arms and uses the
recorded launch-to-release time. It produces comparison results without
opening connections to any device.

Supply the archive verifier with an external file inventory and SHA-256.
Use a fresh output path to check the extracted bytes by a separate read.
Retain the original primary inputs and verifier decision.
