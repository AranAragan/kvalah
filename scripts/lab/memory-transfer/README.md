# Memory Transfer 01

Private pilot. Keep both experimental endpoints off production networks. Build the fragment endpoint with Rust 1.89.0 and locked dependencies. The Windows compute feature is off by default. Source, receipt formats and local checks here are experimental. An APK build, a USB transport or a successful standalone test cannot certify distributed generation.

## Corpus and method

Use the original English [ARC-Easy](https://huggingface.co/datasets/allenai/ai2_arc/tree/210d026faf9955653af8916fad021475a3f00453/ARC-Easy) split by Allen Institute for AI, Clark et al. 2018, [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Retain attribution, revision and license in the private workspace. Changes include four-option filtering, component deduplication, ordering by hashed source ID and labels normalized by original position. The pilot uses 256 train questions, 64 validation questions and 128 held-out questions. Keep the original prompts, labels, table, checkpoints, profiles and diagnostic output outside Git. Never send prompts, answers or model files to a storage node.

The donor is [DeepSeek-R1-Distill-Qwen-1.5B](https://huggingface.co/deepseek-ai/DeepSeek-R1-Distill-Qwen-1.5B/tree/ad9f0ae0864d7fbcd1cd905e3c6c5b069cc8b562), MIT, derived from Qwen2.5. The recipient is [Qwen2.5-0.5B-Instruct](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct/tree/7ae557604adf67be50417f59c2c2f167def9a775), Apache 2.0. Keep the original model licenses. No remote model code. The local Parquet reader uses an independently pinned DuckDB 1.4.4 wheel (MIT) with no extension installation. The pilot is inspired by [Memory Grafting](https://arxiv.org/abs/2605.20948), [target-side reader adaptation](https://arxiv.org/abs/2608.17050v1) and [Engram Adapter](https://arxiv.org/abs/2608.29327). It is a single constrained next-token experiment.

## Reproduction boundaries

Use a fresh private pilot root. The owner keeps a separate evidence pack containing the exact protocol, source and executable hashes, verification procedure and chronological attempt journal. Preserve previous generated outputs. In the isolated Python 3.12 lab environment verify model files and metadata with weights.py before preparing and hashing splits with prepare.py, then pack raw token sequences with tokens.py. Use `kvalah-desktop --memory-pilot-inputs coverage <pilot-root> <new-report.json>` to verify the frozen token coverage and `kvalah-desktop --memory-pilot-inputs row-plan <pilot-root> <new-report.json>` to compare the selected donor rows byte for byte. Both commands check independently pinned inputs. The historical `check_inputs.py` reproducer takes the prepared source and pilot root as its two arguments. Use `kvalah-desktop --memory-pilot-score <pilot-root> <prediction-lock.json> <external-sha256> <new-report.json>` for the paired evaluation. The evaluator opens the separately pinned test labels after both prediction traces pass the frozen lock and cohort checks.

From rust/, run cargo +1.89.0 test -p kvalah-memory-lab --locked --release. The ignored private fixture test expects a new MT_TEST_DIR containing only a validated 3072-byte FP16 row. Never add the row to source control. Test the Windows path with cargo +1.89.0 test -p kvalah-desktop --features memory-transfer-lab --locked --release and run without that feature too. Use the pinned NDK and Android target for the ARM64 release build. android/build-apk.ps1 consumes a new operator-private directory and a pinned MSI public identity. Keep the generated enrollment file and local signing material private. Only install an explicitly approved QA APK. The user must check both pins and start each phone session locally.

The APK build uses the Rust MT01 archive tool to assemble the unsigned APK
and check the signed package against the staged byte digests. The Android SDK
still performs alignment and signature verification. To review an existing
private build directory offline, run the same Rust verifier.

~~~text
cargo +1.89.0 run --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example mt01_apk_archive -- verify <private-apk-build-dir>
~~~

For a protected short qualification, use the absolute Desktop executable and profile paths with
`kvalah-desktop <profile> --memory-short-run --native-capture <desktop-sha256> <recipe-sha256> <route-sha256>`.
The command uses the existing consent for that profile. It writes the native capture under the
generation and returns the accepted receipt after Job drain and settlement. Repeating the pinned
invocation for a consumed generation only reads its existing accepted receipt.

Each phase requires separate opt-in on the enrolled physical host. The local authority binds memory.json and the lab certificate to the exact capability. For the original pilot, the historical paired Windows supervisor takes --memory-run via frames.mjs. Pass the approved executable path, isolated profile, binary hash and recipe hash. Use --memory-stop on that exact profile to revoke permission. Do not launch kernel.py or launch.py directly. Never clear an uncertain fence. Require terminal proof, an empty job, persisted budget and released ownership before the next phase.

Only extract and fit accept the locked train row hashes. Only evaluation accepts validation or held-out input hashes. Offline donor extraction uses final question hidden states aligned by offsets, with one occurrence per training question and minimum support two. The frozen 28-layer donor keeps just the referenced BF16 input and output rows on CUDA. Cross-check the original bytes, then unload the donor and retire its sandbox. Fresh sandboxes run the matched and memory readers against the frozen 24-layer target. All local comparisons use the four scored tokens and the same answer positions. Report the full set of restored and lost answers and paired intervals. Joint scoring latency does not measure token streaming.

## Serving and verifying pages

Keep both lab modes disabled by default. The compute profile is private to a single invocation. The host operator binds the SHA-256 digest of the complete memory.json, the local public certificate, the role mt01-<mode> and a TTL in seconds through the Desktop --memory-consent command. The maximum TTL is 1,500 seconds. Use the existing lab authority and pre-existing daily ledger. Run only through the signed Desktop supervisor with an isolated, no-capability Windows runtime. Before consuming artifacts check the matching consumed and terminal generations, the signed frames and output digests, the debit and quiescence. Revoke with --memory-stop. Preserve uncertain generations for recovery.

Storage endpoints use mutual TLS with pre-enrolled certificate digests. All fragments are finite 1,536-component FP16 rows addressed by SHA-256. One endpoint only serves this laboratory protocol. A phone accepts one explicitly approved session for up to 900 seconds with up to 32,768 cached rows and the Android power, thermal and Wi-Fi checks. USB is restricted to installation and diagnostics. A desktop endpoint runs inside Desktop from its own pre-enrolled directory. Use --cache-consent with the cache.json digest, local leaf digest, scope mt01-cache and bounded TTL. Start --cache-run only after setup. Always use --cache-stop on completion. The private, address-restricted Kvalah pair rendezvous can carry the end-to-end TLS connection between two enrolled computers on the same LAN. Its local operator must authorize both participants. Do not route through external services.

An interrupted in-process cache transfer remains protected. The --cache-reconcile command takes the exact host generation and works only for its original consumed and revoked profile without a terminal success. It requires the exclusive lock, confirmed process exit, an unambiguous transfer owner and a matching budget record. It charges through reconciliation after a crash. An unknown or reused process ID, a foreign profile, a conflicting generation or any other owner blocks recovery. Never edit the ledger or the fence directly.

For the page experiment bind the donor table with layout.py bind and preserve the key-to-digest manifest. The evaluation container receives only the recipient, the frozen reader, held-out token IDs without labels, and a pinned digest index. There is no table in this packet. Stage source rows in the coordinator's private content store. Pass frames.mjs the absolute Desktop path, profile, Desktop SHA-256, memory.json digest and private route.json digest. The route pins the client executable, coordinator identity directory and enrolled storage nodes. A fresh receive directory prevents a staged upload from satisfying a download. Each request selects the longest matching suffix. Only digest keys go on the wire. Check one signed reply per sequence, the delivered bytes and order, then the signed digest of the page actually consumed by the model. Use receipts.mjs check with the transcript, separately trusted peer pin and received store. The signed device frames prove origin within the session. Check the resulting four logits separately against the locked local memory trace for every question.

Compare score-local with score-three and score-four. A two-node score-phone diagnostic and the deliberate midpoint outage in score-drop are separate tests. Count distinct keys, distinct content objects and actual bytes separately. The host TTFT clock starts before lookup and ends when the host receives the signed result of a one-token constrained answer. It includes waiting for duty-cycle admission. Report setup and whole-session throughput separately. Do not interpret this as free-text decoding speed or a fraction of knowledge transferred.

## MT01.1 session controls

Use the laboratory feature only in newly enrolled profiles. An unchanged consent
keeps the existing idle requirement. An operator can explicitly authorize
selected MT01 roles in the consent scope, for example
`mt01-cache:active:preflight,read,write` or
`mt01-score-phone:active:preflight,score,read,write`. The latter authorizes
scoring, authorized downloads, and optional uploads in that one profile.
Preflight permission alone cannot authorize a fragment read, write, or a score.
Training and unrelated profiles still require their own original policies.

For a new broker configuration set `route_sha256` in the one-use memory recipe
before granting consent. The Windows Desktop verifies the route digest and
enrollment before the Node broker starts transferring. The broker stops when
the checked consent changes, expires, or is revoked. Set
`verified_cache_rows` to a bounded number from 0 to 512 per connection.
Each hit refers to the first signed delivery on that connection. A new
connection begins with an empty in-process cache. With `seed_policy` set to
`already_placed`, the broker reads from the approved stores without sending
a copy of the bank first. A missing fragment fails closed.

A QA `score-drop` route can set `s21_failover` to `replica` or `none`.
The optional `s21_test_drop_at` is a zero-based question index. It asks the
local test client to close its own TLS connection after receiving half of one
uncached fragment and before saving the object. Use a fresh receive directory.
Check the interruption and page journals. A transport failure can select an
already authorized replica. Signature and integrity failures remain errors.

The Android app starts a finite data transfer service only from local consent.
The notification and activity expose Stop. The service records its last outcome
in app-private storage and Android can restrict or stop it. A run with the
screen on cannot establish successful operation with the screen locked.

## Attempt evidence

The driver records the start before authorization and preserves its native
process exit separately from the verified terminal frame. A peer startup
failure has no native exit status. Clock durations come from the local
monotonic clock.

After verifying the signed frames, artifact and resource ownership, archive the
separate runner result, Stop request and reply, and cleanup proofs. Use
`kvalah-desktop --memory-attempt-outcome create FACTS OUTPUT` to publish a
version 2 attempt record once. Use
`kvalah-desktop --memory-attempt-outcome verify RECORD` to recompute its
verdict. Corroborate the facts with the primary evidence. For version 1
records use `--memory-attempt-outcome legacy ENDED LAST_FRAME PRODUCER`.
The producer is `cycle-stop`, `observer-runner` or `unknown`. Only a
confirmed producer assigns the historical `status` field to Stop or the
runner. For an expected negative scenario, the work outcome and its verdict
are reported separately.

## Short page bind, transition and configuration check

A verified fragment read is not a page, and a page file is not CUDA use. After the signed broker proof, Desktop writes `cuda-page-bind.json` beside `page-0` and the following pages. The bind names each page digest, sets `grants`, `model_started_by_bind`, `opens_connection` and `quota_debited` to false, and is required before `kernel.py` moves a page tensor to `cuda:0`. A digest mismatch, a non-finite fragment or a bind that grants anything stops before that transfer.

`score-short` can reuse a sealed delivery from the same grant before compute starts. Desktop recomputes the exact CUDA bind from the authenticated broker proof and verifies the actual bytes again. The trusted supervisor compares the four scores in each signed CUDA frame with the pinned local predictions in the private host authority. It commits the accepted receipt after terminal acknowledgement, process drain and resource settlement. `--memory-short-result` returns the receipt digest for the same grant without opening a peer session or dispatching CUDA.

`score-short-four` has its own consent and a `short_prior` entry naming the generation and SHA-256 of an accepted `score-short` receipt. The authority verifies the predecessor, the reference, the current Desktop and both common peer identities. A delivery-only receipt cannot act as a predecessor. Current S21 readiness comes from the existing authorized ADB management server using the private host enrollment `mt012-s21-enrollment.json`. Desktop checks the registered phone and route, installed APK and native digests, service and process, display and keyguard before opening the product connection. The product session still verifies the independent mTLS identity. A locked or unknown observation closes admission.

`score-short-cache-v1` qualifies the per-peer 512-row cache on the same frozen
indices [1,2,3]. Use a freshly accepted `score-short` predecessor and distinct
qualification grants at Desktop and each peer. A predecessor is consumed by
one continuation. Each cache reference must identify an earlier signed read
in the same peer session. The expected remote plan has 13 ROG, 15 Mac and
12 S21 reads, plus one close per peer. The accepted receipt has its own format.

`kvalah-desktop --memory-stand-readiness MANIFEST` reads a stand manifest. Its report is `stand-readiness` with `physical: NOT_RUN`. It does not grant consent, start a model, open a product connection or debit quota. Exit 0 means the listed devices, artifacts and contracts are present. Exit 3 means something in the manifest is missing. Neither exit is a physical PASS.

Bounded preparation of `score-short` (1 row), `score-short-four` (3 rows) and
`score-short-cache-v1` (3 rows) leaves `FULL_RUN_ALLOWED` false. The native
campaign authority checks its independent approval and live observations
before it can authorize a full run.

Run `kvalah-desktop --memory-evidence-inspect <evidence-dir>
<independent-anchors.json> <authority-dir> [verifier-pin]` to list missing
or invalid inputs in one pass.
The independent anchors identify the commit, tree, Desktop, helper, peer
certificate pins, peer binaries, APK, Android native image and Cargo.lock.
Use `--memory-evidence-prepare` to write the exact static index once and print an unsigned request
when all ten documents and three verified transcripts pass intake. The
independent reviewer must replay the primary records before signing it.
The verifier signs the schema 2 request with its own `issued_ms` and
`expires_ms` UTC bounds inside the trusted verifier certificate validity.
Each native execution grant must fit within that signed interval. The build
document binds the approved identity of each storage peer to the active route.
Use `--memory-evidence-verify` with the verifier pin obtained independently of the evidence to
check the returned approval. The tool reports its checks without issuing
consent or preparing a live session.

## Private Memory Lab acceptance

Run the four private replays locally on the same commit as the public checks.
The operator supplies the original frozen fixture directory (`MT013_FIXTURE_DIR`),
the selected rows (`MT013_QUALIFICATION_ROWS`), the archived traffic directory
(`MT013_ARCHIVED_TRAFFIC_ROOT`) and the frozen reference (`MT013_REFERENCE_FILE`).
Use a fresh disposable `MT_TEST_DIR` with a copy of the real `row.fp16` and no
cache. The corruption test deliberately alters its own cache copy.

```sh
cargo test --manifest-path rust/Cargo.toml --locked --release -p kvalah-memory-lab --lib -- --ignored
```

Require all four named private tests in the local log. Missing inputs are a
failure of the private check. Public runners exercise the signed read and
terminal verifier with an ephemeral test key. That test carries no physical
credit. Keep the archive, reference, private fragments and keys off hosted runners.

## MT01.2 traffic and outcomes

A scoped peer transfer holds a durable allowance against the host MT01 ledger
before opening TLS. The meter counts TCP socket bytes used by TLS in both
directions, including handshakes, partial reads, writes and retries. Application
payload, cache hits and TCP/IP overhead have separate meanings. Completed
clients report the measured bytes with the enrolled signature, peer identity,
run and consent generation. If the final report is lost, the full allowance
remains charged. A cache hit never charges another connection read.

The isolated test profile can pin a smaller `traffic_limit_bytes` in its
approved route or cache manifest. This ceiling is applied to the host's shared
daily MT01 ledger across sessions. The native protocol also bounds each connection.
The Android local Stop asks the native process to close its guarded transport and produce its final meter. It is forcibly stopped after one second if still alive. A missing meter keeps the reserved debit. Other existing protective stops still terminate immediately.
The Android QA consent button applies a 262,144-byte daily ceiling to the tested session. QA traffic also spends the same ordinary daily allowance. The app rejects an exhausted QA allowance before starting the native listener. The app displays the reserved, measured and durable QA counters for audit. Compile and run TrafficAccountCheck.java on the host JVM with android.jar to test rollover, uncertainty and settlement.

A signed fixture and a restart are needed to validate the physical budget path. Android keeps its traffic allowance in the app service
journal and checks it before starting the native endpoint.

The driver emits schema 2 outcomes. An independent verifier must assess the
delivered result, quiescence and resource release. Treat the exit codes of the
driver, the supervised executor and Stop separately. The Rust outcome tests
cover the format and decision, and the Desktop CLI tests cover verification and
exclusive publication. The Python implementation provides a historical oracle
for differential checks.

## Starting the enrolled S21 from the lab host

Build the signed lab APK with both frozen read assets and its matching ARM64
binary. Verify the package, the old signing certificate, native image and
phone identity. Stage the new image digests in the private S21 enrollment
before qualifying a new candidate. Keep old evidence and credentials out of Git.

For a protected campaign, Desktop uses the registered Android SDK executable
and the existing authorized ADB server. It checks the USB serial, device
model, Wi-Fi address, installed images, keyguard and app identity against the
private enrollment. The app requires its own local consent.

Select **Автозапуск с MSI · 4 часа** and confirm **Разрешить серию** on
the phone once. This optional window applies only to the pinned lab MSI
and lives in the foreground application's process. It permits one read-only
short check and at most 16 separately authorized MT01.3 sessions. Stop,
failure, expiry or process death revokes the window. Opening the app,
returning to it and submitting an intent do not give consent. Manual
single-session and quota modes remain separate.

The commands take the existing protected profile with a fresh 16-character
lowercase hexadecimal run identifier in the admitted S21 route.
The USB receiver is registered while the lab activity is visible and requires
the sender to hold the system DUMP permission. The APK requests no such permission.

1. After native consent and static verification, run
   `kvalah-desktop <profile> --memory-campaign-phone-prepare`. Desktop derives
   the scope, cache and expiry from the admitted profile. Android prepares a
   signed observation without reserving traffic or opening its listener.
2. Refresh the observation with `--memory-campaign-phone-refresh` when needed.
   `--memory-campaign-phone-status` saves the original observation beside the
   live `readiness-s21.json` input. Collect the other three observations in
   parallel, then run `--memory-campaign-assemble-readiness`. The native
   verifier checks the four signatures, scope, image identities, budgets and
   the five-second freshness limit.
3. From the protected profile run `--memory-campaign-phone-start`. Desktop
   rechecks the grant and independent approval, records the one-time submission
   and sends the signed proof directly over authorized USB. Android verifies
   scope, generation, read grant, expiry and replay state before opening its
   listener. Desktop confirms the exact listener without connecting to it.
   `CAMPAIGN-PHONE-START-ISSUED.json` records the one-time submission before
   it goes over USB. `CAMPAIGN-PHONE-LISTENER.json` is written only after a
   timely listener observation. Submission and confirmation use the same
   deadline. If the response arrives late, use status and recovery for that run.
   The protected runner rechecks readiness before starting on MSI.
4. Use `--memory-campaign-phone-status` after a lost response. A saved outcome
   is returned for the same run and the native trace is checked against the
   enrolled pin, read grant and reservation. A missing receipt leaves the
   outcome unknown. Keep the one-time submission marker and use authority
   recovery to reconcile the attempt.

The separate **Автозапуск с MSI · одна проверка кэша** confirmation authorizes
one [1,2,3] session with 12 pinned S21 reads and X through
`--memory-short-phone-qualify`. The older `android/s21_control.py` and its
tests are available for historical reproduction.

USB manages the app only. Read results exclusively via Kvalah mTLS. A
submitted command is not a transfer receipt. Verify successful terminal,
usage and release independently. Keep all private observations local.
Run `test_s21_control.py` on the host and `SeriesCheck` alongside
`TrafficAccountCheck` on the JVM. Set `KVALAH_MT013_S21_COLD_ASSET` to the
approved private cold asset for the exact native read-order test.
