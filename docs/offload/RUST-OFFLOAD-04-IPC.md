# RUST-NEXT-04 — native IPC

The profile writer owns a randomized local endpoint. Unix uses a socket inside an owner-only 0700 directory. Windows uses a named pipe with the current user SID, a protected DACL and rejection of remote clients. A simultaneous open can see ERROR_PIPE_BUSY while the listener allocates its next instance. The client retries that specific pre-dispatch error for at most three seconds. It never retries a request after writing to the pipe. The service admits at most 32 sockets and creates no TCP listener of its own.

Clients present a strict version 1 JSONL hello with a workspace or device credential. For workspace clients the binding includes the opened directory identity and SecretFilter. Each authenticated connection receives a new client ID. The resulting scope fixes its callable methods. Device connections can call status, metrics, lease and release. Workspace connections can call status, metrics, compute and delegate. The MCP implements batch and auto on those methods.

Requests carry increasing numeric IDs, a finite deadline and an optional background priority. Cancel applies to a request on the same connection. The service closes connections on malformed frames, invalid authority or an oversized message. Requests are limited to 256 KiB and responses to 4 MiB. Lease release is acknowledged after its owner records quiescence.

MCP transports use KVALAH_OFFLOAD_IPC_ENDPOINT and KVALAH_OFFLOAD_IPC_TOKEN in shared mode. The endpoint and separate workspace and device credentials are generated at each start and delivered in the private Desktop ready record. Socket loss cancels that client's subscriptions. The next operation can reconnect to the configured instance. A call with an ambiguous result is never replayed. A restarted launcher must supply the new endpoint and credential.

## Crash and operating system acceptance

The SDK fixture kills the Desktop process that owns its disposable profile, checks provider EOF, verifies the old endpoint is closed, and opens the same profile with a new endpoint and rotated credentials. Unknown dispatch remains fenced across the restart. A second Windows or Unix principal probes only from an isolated Hosted job. [Acceptance matrix](RUST-OFFLOAD-34-ACCEPTANCE-MATRIX.md)
