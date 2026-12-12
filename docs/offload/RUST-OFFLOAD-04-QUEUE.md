# RUST-NEXT-04 — bounded queue

The Rust dispatcher has independent CPU and model lanes with one active job per lane. It caps pending work at 64 jobs, per-client inflight subscriptions at 16, and subscribers per job at 16 by default. Dispatch chooses interactive jobs first, rotates client ownership within a priority, and services old queued work after the aging threshold. Separate per-request deadlines, queue timeouts and execution timeouts remove expired subscriptions.

A shareable key must be constructed by the service from the checked authority and input snapshot. Requests without a valid immutable sharing contract omit this key. Two different authority digests cannot coalesce. Cancelling the last subscriber emits a stop request. The lane stays reserved until the caller verifies backend completion. A stale completion cannot acknowledge the next job in the same dispatcher. Shutdown expires queued subscriptions and drains active work.

Tests exercise ten clients, two lanes, aging, input isolation, overload, individual and final cancellation, timeout and stale completion. Native Desktop now hosts the queue and retains ownership across a restart. The service can join identical inline jobs under the same checked namespace and provider settings. Requests with file sources stay separate. No queued work is replayed across a restart.

## Concurrency evidence

Ten clients exercising deterministic jobs, live generation, and shared GPU access have independent evidence. The SDK tests cancel one subscriber while its peers retain the shared job and cancel the final subscriber by disconnecting during synthesis. [Acceptance matrix](RUST-OFFLOAD-34-ACCEPTANCE-MATRIX.md)
