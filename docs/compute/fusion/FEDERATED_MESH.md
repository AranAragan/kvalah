# Expert aggregation

The reducer receives the expert ID, round ID, exact parent, frozen digest and schema digest, algorithm configuration hash and trusted per-assignment supervised token counts. It verifies declared payload digests, finite values and an L2 limit. Duplicate task IDs and duplicate devices in a round are refused.

Regional accumulators retain unnormalized FP64 numerators and the original token counts. A global step divides by total tokens once. FedAvgM, FedAdam, FedYogi and the DiLoCo-inspired Nesterov outer update apply once to the global pseudo-gradient. FedProx requires a positive local proximal coefficient. The PyTorch helper supports the corresponding local penalty. Training provenance and a worker's faithful execution are distinct from validation of signed claims.

## Signed exchange between coordinators

The Global Coordinator signs a plan for one expert and checkpoint. The plan pins regional public keys, assignments, worker identities, token counts, the optimizer configuration and the plan expiry. Each regional coordinator reduces its own already verified updates to FP64 numerators and signs a manifest that binds the payload to the plan. The global reducer recomputes every regional divisor from the original assignments, checks signer and scope, and refuses repeated assignments, devices or regional bundles. A candidate can be produced as soon as the planned expert quorum is met.

```powershell
node compute/fusion/cli.mjs mesh-key "<regional-state-dir>"
node compute/fusion/cli.mjs mesh-plan "<global-fusion-dir>" "<draft.json>" "<signed-plan.json>"
node compute/fusion/cli.mjs mesh-collect "<regional-state-dir>" "<collect.json>" "<new-regional-bundle>"
node compute/fusion/cli.mjs mesh-merge "<global-fusion-dir>" "<merge.json>" "<new-candidate-bundle>"
```

- `draft.json` contains `round`, `assignments`, `regions` and optional `ttl_ms` and `max_norm`. The round descriptor carries the same lineage and optimizer fields as the existing `aggregate` command. Each region contains `id` and `publicKey`.
- `collect.json` contains the path to the signed `plan`, the pinned `globalKey`, the local `region`, the `base` checkpoint file and an `updates` list. Update records use the existing reducer fields and a local `file` reference. Stage the base and plan on each regional host through an approved path.
- `merge.json` contains the `plan` path, regional `bundles` and an optional `previous` candidate directory. The previous signed optimizer state must belong to the current parent. The CLI writes checkpoint, both optimizer moments and a global proof in a new candidate directory. Publishing still requires the existing Validation gate.

The CLI tests compare six optimizer paths with the original reducer under unequal regional weights. They exercise a second FedAdam round after restoring state from disk. The standalone mesh exchange operates on full trainable updates and the existing buffered expert size range. The production Worker queue still performs its existing central reduction, including masked FedAvg. Autonomous routing, transport between regional services, nested group scheduling, and a hardware run remain open.
