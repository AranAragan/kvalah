# RUST-NEXT-04 — native IPC

The Node oracle defines strict hello/call/cancel messages and methods for compute, status, metrics, state, delegate, batch, auto, lease and release. Native MCP still accepts JSON-RPC over stdio. It currently reports `computeService:false`.

The platform library's `PrivateListener` already creates a 0700 Unix socket namespace and a Windows pipe with an owner-only DACL and remote-client rejection. It accepts a single diagnostic connection. A persistent service needs multi-connection handling and a single startup owner before reusing this primitive. Authentication and scope validation must occur before enqueueing, with deadlines for incomplete and oversized frames. Bind credentials to an already opened workspace identity and immutable policy. Device-only credentials can receive authorized status and metrics and use only their own lease after ownership integration.

Production gates remain open for wrong-version requests, cross-workspace and device isolation, named-pipe DACL checks with an independent account, EOF, concurrent instances and the recovery of an owned service. The existing Node socket and token contract remain usable.
