# RUST-NEXT-04 — bounded queue

The Rust dispatcher has independent CPU and model lanes with one active job per lane. It caps pending work at 64 jobs, per-client inflight subscriptions at 16, and subscribers per job at 16 by default. Dispatch chooses interactive jobs first, rotates client ownership within a priority, and services old queued work after the aging threshold. Separate per-request deadlines, queue timeouts and execution timeouts remove expired subscriptions.

A shareable key must be constructed by the service from the checked authority and input snapshot. Requests without a valid immutable sharing contract omit this key. Two different authority digests cannot coalesce. Cancelling the last subscriber emits a stop request. The lane stays reserved until the caller verifies backend completion. A stale completion cannot acknowledge the next job in the same dispatcher. Shutdown expires queued subscriptions and drains active work.

Tests exercise ten clients, two lanes, aging, input isolation, overload, individual and final cancellation, timeout and stale completion. The scheduler is in-process. Native Desktop's durable ownership and proof of quiescence are required across a service restart. Job identity on the wire must include the service epoch before enabling replay.
