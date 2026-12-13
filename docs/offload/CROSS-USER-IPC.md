# Two-principal IPC acceptance

Use two independently authorized standard sessions on one physical device, a new empty shared lab directory writable by both accounts and the same checkout. No production profile or credential is needed. Do not change permissions, impersonate a user, elevate the observer or grant access to the socket. Use only an existing directory approved for test exchanges, outside any private profile. Use the trusted absolute Desktop executable built from the revision under test.

In the independent session start `python -I rust/tests/offload/ipc-cross-user.py peer <exchange>`. Within the observer's deadline the owning session starts `python -I rust/tests/offload/ipc-cross-user.py owner <exchange> --binary <desktop> --seconds 90`. Keep independent stdout logs on each side. A nonce and public endpoint identify this run. Do not archive the exchange directory. No bearer credentials pass through it.

Require two distinct OS principals, independent observation logs with matching nonce, OS access denial between two owner connections, successful child exit and endpoint retirement. Validate both logs, including the principal of each actually logged-in session. An error connecting to a retired endpoint, or rejection at protocol level, does not prove OS access denial. Run the separate IPC SDK suite for cancellation, lost clients, credential binding, ownership and replay.

A missing second session is a blocked physical check. A same-principal negative control must also stay blocked. Reuse neither a previous exchange nor its nonce.
