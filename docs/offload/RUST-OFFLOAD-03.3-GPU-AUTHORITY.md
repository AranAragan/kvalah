# Physical authority probes

Use separate synthetic profile roots, no user enrollment or active outbox. Check free memory, thermal and power sensors, idle and exact backend compatibility before admission. Keep the signed receipt, owner generation, device telemetry during computation, refused overlapping request, cancellation acknowledgement, quiescence and subsequent admission together. Without all observations the physical gate stays open. Chat is a separate existing control.

| Workload | Required independent fixture |
|---|---|
| Worker | Disposable enrollment and coordinator, signed lease for a genuine GPU task, matching model and authorization |
| Training | Approved local CUDA training runtime and matching training weights or MLX training environment with attested weights |
| Fusion | Compatible model, independent test checkpoint, supported training adapter, preflight calibration and signed assignment |

A synthetic GGUF serving run cannot substitute for these workloads. Do not modify another registration to make a test possible.

## Cross-user procedure

Only the owner may authorize another account. If needed, on Windows use Settings → Accounts → Other users → Add account → Add a user without a Microsoft account. Leave account type Standard. On macOS use the existing authorized QA login or System Settings → Users & Groups → Add User → Standard. Use two interactive sessions on one host. No admin rights for the observer and no changes to ACLs or TCC. Place a reviewed copy of ipc-observe.py and a Python interpreter where each user can run them independently.

1. Owner runs `node rust/tests/offload/ipc-lab-owner.mjs PATH_TO_KVALAH_DESKTOP 180` in the QA checkout. Keep this window open. Only the endpoint name is printed.
2. In another owner console run `python -B rust/tests/offload/ipc-observe.py 'ENDPOINT'` (python3 on macOS). Require CONNECTED.
3. While the same process is alive run the same observer under the independent user. Require ACCESS_DENIED on Windows or EACCES on macOS. Compare the same endpoint hash and different principal hashes. The hashes are local evidence only.
4. Repeat the owner control before expiry. A missing endpoint, busy pipe, timeout, wrong token, or SSH rejection cannot count as an OS denial. The owner harness closes its own Desktop through the parent pipe and removes only its temporary directory.
