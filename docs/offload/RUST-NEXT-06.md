# RUST-NEXT-06 — Authenticated Distributed Offload

Status NOT IMPLEMENTED. SSH deployment of isolated test programs is outside the product protocol.

1. The originating host applies the workspace grant, path identity, size and SecretFilter rules. Only an explicitly permitted, immutable content-addressed snapshot and a minimal logical path manifest may leave the host. No remote directory browsing or local path resolution.
2. Sign a domain-separated versioned envelope over the canonical manifest digest, origin, intended worker, task ID, input and policy digests, model/runtime digest, scope, generation, nonce, expiry, result limit and resource budgets. Pin enrolled peers over authenticated transport. Reject replay, stale generations, unknown fields, digest mismatch and unsupported policy before reading inputs.
3. Verify every chunk and final snapshot. Each device independently enforces its Governor and exclusive resource lease. Persist accepted task ID, generation and digest before starting. A signed cancellation targets the exact generation. An expired or superseded generation cannot publish or restart work. Release only after terminal acknowledgement and quiescence.
4. Sign the receipt over the assignment digest, worker, generation, model digest, cancellation state, output manifest, measurements and evidence ranges. Persist it in an outbox before sending. The origin checks authority, receipt, exact quote bytes, scope and result policy against its own snapshot. A verified literal does not establish arbitrary meaning.
5. Use a unique commit key (origin, task, generation). Commit once transactionally. On lost ACK reconcile by authenticated lookup or resend of the same signed receipt. Never repeat execution solely because a reply was lost. Keep retained chunks pinned through reconciliation and collect only unreferenced terminal state.

Test revocation, replay, conflicting receipts, scoped input changes, disconnection at each durable boundary, local denial, stale device, cancellation and recovery with independent hardware before activation.
