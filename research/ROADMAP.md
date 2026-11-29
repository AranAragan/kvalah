# Research roadmap

1. Controlled stability study: same initial weights, same supervised data, central versus masked distributed updates, fixed assignments, learning-rate sweep, single-layer and joint ablations, validation rollback.
2. Resource efficiency: resident backbone in the Fusion path, measured cold/warm profiling, explicit scheduling/validation timing, hardware-keyed planning, safe local admission.
3. Domain specialization and routing: group-disjoint datasets, held-out executable tasks, routing diagnostics, repeated seeds, matched quality controls.
4. Heterogeneous hardware: physical M1 Pro Fusion training, precision-matched CUDA/MLX controls, repeated hardware measurements and opt-in policy validation.
5. Network research: cross-host forward/backward on real models, storage-only volunteers, privacy, revocation, failure recovery, adversarial updates and measured communication cost.
6. Scale only after these gates pass. 100B parameters is a long-term research target, not a demonstrated capability.

## Proposed research discussion with Mistral AI

Seek feedback on stable modular expansion of Ministral, meaningful matched baselines, and a scoped volunteer-computing pilot. No affiliation, endorsement, funding or collaboration is currently asserted.
