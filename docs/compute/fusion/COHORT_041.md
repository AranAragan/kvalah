# Three-device routing experiment

This is a lab-only Desktop protocol. Windows CUDA hosts occupy slots 0 and 1.
An Apple Silicon MLX Worker occupies slot 2. The three recipes enrol one,
two or three devices. Slot 0 executes every unassigned logical shard. Every
recipe uses the same three logical shards, order, optimizer and token budget.

## Reproduction

Use disposable profiles, a private LAN, the existing laboratory resource
authority and pinned Qwen2.5-0.5B-Instruct files. Leave the production
installation and registered devices untouched. Build Desktop from the
same source tree on both platforms. Windows needs the CUDA lab Python with
PyTorch, Transformers, tokenizers, NumPy, safetensors and PEFT. Apple
Silicon needs the Metal build of MLX, NumPy and tokenizers. The embedded
stage reads local model files only. Each device holds the complete frozen
model. This is data parallel training and does not pool VRAM.

1. Create a private profile for each device. On Windows use
   `scripts/lab/New-KvalahPairProfile.ps1 -Profile <absolute-path> -Action Identity`.
   On macOS use a new owner-only directory, marker `.kvalah-desktop-lab`
   containing exactly `kvalah-desktop-lab/1`, a private P-256 PKCS#8 DER
   `key.der` and a short-lived self-signed X.509 v3 DER `leaf.der` for TLS.
   Keep each private key on its original host. Exchange only the lowercase
   SHA-256 fingerprints of the leaves over an authenticated channel.
2. On Windows use the same script with `-Action Enroll`, `-Task cohort-1`,
   `cohort-2` or `cohort-3`, `-Members` in slot order, `-Role Coordinator`
   or `Worker`, `-GpuUuid`, `-Python`, `-Model`, `-Experiment`,
   `-Seed 39017` and `-Limit 3`. The limit counts consecutive seeds. For a
   pair or triple include the other Windows host's `-PeerPin`, the first
   link's private `-Endpoint` and `-WorkerIPv4`. The optional owner-operated
   relay requires `-Rendezvous` on both Windows hosts. Only the three-host
   coordinator takes `-ThirdEndpoint`, the private endpoint bound by the Mac.
3. Enrol the Mac locally. Copy only the public job object and ordered list
   of fingerprints. In its private `pair.json` use those identical `job`
   and `members` values, local absolute `model` and `python` paths, `uuid`
   set to `apple-silicon`, `coordinator` and `rendezvous` both false,
   `endpoint` set to its own third endpoint, `worker` set to the approved
   coordinator IPv4 address, `pin` set to the coordinator fingerprint and
   positive integer `layer_us`. The Mac is a Worker even though it accepts
   the second mutually authenticated connection. No network path chooses
   an interpreter or a model directory.
4. Check workload, pressure, AC and real idle on every host. Export the
   approved local `KVALAH_LAB_AUTHORITY_DIR`. Run
   `kvalah-desktop <profile> --pair-run` on Workers and the coordinator
   within the connection window. The Desktop UI can also launch the
   coordinator with `--profile-base <new-directory> --pair-profile <profile>`.
   User activity queues admission for up to 900 seconds before connecting.
   Start remote listeners only when admission is near. Their connection
   deadlines are separate. Revoke a profile to cancel. Mid-run resource
   denial stops the stage. Do not relax the policy to obtain a result.
5. After success run `kvalah-desktop <coordinator-profile> --cohort-eval`
   locally. Use `python scripts/lab/score_cohort.py <profile>/evaluation.json`
   with NumPy. Compare the three complete reports with identical targets
   and baseline generation. Reports from earlier padded evaluators must be
   regenerated. The UI checks the evaluator, contract, seeds and adapter
   digests before showing scores. Keep profile files, signed frames, device data,
   endpoint details and evidence outside Git.

## Checks and limits

The coordinator checks all pins, model, tokenizer, token IDs, case order,
seeded frozen factors, the first eight input and label pairs and the first
update before training. The probe samples one batch and does not attest
the runtime attention mask or every position in a full forward pass.
Against slot 0, gradient cosine must reach 0.995 and relative L2 must stay
at or below 0.10. Update cosine must reach 0.95 and relative L2 must stay
at or below 0.32. The first 64 logits have a 0.02 relative L2 bound and the
loss has a 0.05 absolute bound. This test allows bounded numerical differences. Signed receipts demonstrate what enrolled code
reported. They cannot establish remote hardware integrity on their own.

Each of 12 rounds assigns 32 balanced examples per shard. Four batches of
eight train rank-8 output projections on layers 20 through 23. The optimizer
resets at each round, with Adam updates, clipping at one and no weight decay.
A is fixed and B is averaged in FP64 in shard order, with equal target
counts. The output is converted to FP32. Every committed child has one
parent. Worker acknowledgements require a durable matching submission.
A restart can replay a committed child without applying that update twice.
Interrupted uncommitted work can run again and consumes real budget.

A separate Transformers evaluator scores greedy output, including EOS, on
240 validation cases, 512 test cases and 112 controls. It checks all eight
adapter tensors, unloads the in-memory PEFT adapter, reloads from disk and
regenerates each answer. Repeated evaluation uses a fresh export directory.
The evaluator batches equal-length prompts with no padding, checks all raw
logits for finiteness, rejects missing or repeated case IDs and restores
the original case order. It also probes one left-padded validation batch
for numerical diagnostics. Probe outputs never enter the scores. The
primary comparison is against the frozen base on a synthetic routing task.
The paired bootstrap clusters the 512 cases by 32 symptoms within classes
and shares resamples across seeds. This measures case variation with those
seeds fixed. The score gate also checks class coverage, answer format, exact
reload, no loss on any seed and original-skill controls. Any failure keeps
the overall gate closed. Report total training time separately.
