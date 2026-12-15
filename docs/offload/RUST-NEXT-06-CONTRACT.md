# NEXT-06 — signed CPU contract, isolated review

This is the contract-only checkpoint permitted by the master program while PR #11 remains partial. The product transport described in RUST-NEXT-06.md is still NOT_IMPLEMENTED. No sockets, network MCP, production registration, service dispatch, remote inference, CLI, model or shell are added here.

## Trust and scope

The host supplies pinned peer identities, fresh local sensors, a trusted clock, the existing local Governor, one private database per role, serialized restart recovery and authenticated transport. A host must enforce peer authentication and disallow concurrent owners of one database. A signed peer claim cannot replace those checks. No mock sensors may be used for physical admission. Keys in tests are random and transient. The new crate reuses the workspace lockfile and existing protocol canonicalization, SHA-256, Ed25519 and SPKI verification.

A local workspace read cannot issue a task by itself. The only export constructor reads one explicitly named text file via the protected scope, refuses hidden components, denied material and data above 64 KiB, and asks TransferConsent to authorize this workspace, relative path, digest, length and worker. A host must obtain an independent current decision for that transfer. Only immutable bytes, an opaque scope and the manifest for the logical name "input" may cross. Recheck consent before actual dispatch. The receiving workspace runs its own secret policy. No private model caches, path resolution or credentials are delegated.

## Wire and limits

All messages are bounded to 4096 bytes and canonicalized. Sign the canonical tuple [domain, body], verify strict wire equality, reject unknown fields. Domains are kvalah/offload/{capability,task,cancel,result,commit}/1 with separate schemas. Challenge, audience, pinned signer and at most 30 seconds bind a capability offer. Require fresh, single-use challenges from the host. The CPU class supports only whole-input/1 SHA-256 on native-cpu, 8 MiB admission requirement, zero model context and null model. Match exact runtime and policy locally. No claimed remote memory value can enable a task.

The assignment binds peers, task, monotonic generation, nonce, expiry (at most 120 s remaining), duration (100–30000 ms), result limit (1536–4096 bytes), capability, opaque scope, byte count, manifest, snapshot and exact-generation cancellation. SHA-256 of the signed wire identifies dispatch. Register before sending. Verify again at execution, pass the existing local offload admission and acquire a real Governor permit. A synchronous hash polls every 4096 bytes. Only release after local work is quiescent. Never extend a lease because of a delayed response.

A result binds dispatch, peers, task, generation, snapshot, model, backend, half-open byte range, output and digest, verification, cancellation, elapsed execution time and terminal status. Time is worker-reported. Origin recomputes the complete expected result on its own immutable authorized bytes. A valid signature alone never proves content. Cancelled output is absent with an empty range. Commit ACK covers both assignment and exact receipt digests.

## Durability, revocation and limitations

SQLite with FULL synchronous transactions stores unique origin/task/generation and origin/nonce. Worker persists received → verified → admitted → started → running. Signed cancellation targets the assignment digest and generation. It can enter cancelling before execution or through another local database connection during the CPU loop. Terminal and persisted are one transaction. Cancel racing finalization either yields a cancelled result or an explicit conflict. Origin issued → committed compares the complete signed bytes. Resend the stored receipt on lost ACK. Repeated commit of identical bytes reports fresh=false, divergent bytes fail. A verified ACK moves persisted → reconciled. Stale generations fail. No promise of exactly-once execution or distributed atomicity.

After exclusive restart, unfinished execution is quarantined. No blind retry. Restore the exact assignment using a newly authorized export and the original signed wire kept by the host. A missing export, ambiguous outcome, clock anomaly or an unrecoverable state can require manual reconciliation. At 2048 records a database fails closed. Replay-preserving compaction, production encrypted persistence of origin inputs, admission to an authenticated queue, key rotation, trusted identity provisioning, transport and lifetime supervision belong to subsequent review.

## Reproduction and acceptance

Run `cargo test --locked --manifest-path rust/Cargo.toml -p kvalah-remote-offload -- --nocapture`. Six synthetic tests cover consent, secret filtering, peer and policy binding, signed challenge, expiry, altered envelope, changed input, incompatible model, insufficient memory, stale telemetry, closed Governor, cancel before admission and during execution, duplicate cancel, late cancel, both database reopens, unconfirmed completion, ACK loss, replay, stale generation, conflicting signed receipts and independent proof checking. The next06 line contains only synthetic source instructions, public keys, signed messages and elapsed test time. That aggregate includes intentional negative cases. It cannot measure network or inference latency.

Contract tests ran locally on Windows with locked MSRV check and strict Clippy. Physical multi-device dispatch, reverse roles, transport failures, network overhead, remote model operations, distributed benchmark, GPU cancellation and recovery remain NOT_RUN. No owner review or acceptance of upstream is inferred.
