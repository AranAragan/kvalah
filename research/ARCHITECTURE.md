# Architecture

The LAN coordinator manages model and dataset identities, opt-in devices, immutable assignments, leases and versioned checkpoints. Workers validate admission against local policy, receive artifacts, run local training and return authenticated updates. The coordinator commits a round only after its required contributors are accepted; evaluation is a separate stage.

## Two training paths

- **FFA-LoRA:** a shared frozen backbone and A matrices, trainable B. The global B is the target-token-weighted mean of local absolute B tensors.
- **Expert Fusion:** independent low-rank or gated FFN modules can be attached to selected layers. A composed model may include token routing and repeated layer execution. Loop passes reuse weights and do not add unique base parameters.

In partial training, each worker holds the full backbone but trains an assigned mask. For tensor j, the next value is the weighted mean of submitted values containing j, using only their supervised-token counts in the denominator. If no contributor covers j, the parent bytes remain. Frozen tensors must not be updated. This is not model-parallel cross-host backpropagation.

The source [architecture notes](https://github.com/AranAragan/kvalah/blob/a6e4ed89f67aa3444df09210969bfc64639feaff/docs/compute/fusion/EXPERT_FUSION_ARCHITECTURE.md) and [dev.4 status](https://github.com/AranAragan/kvalah/blob/a6e4ed89f67aa3444df09210969bfc64639feaff/docs/compute/fusion/ADAPTIVE_DEV4_STATUS.md) provide implementation details. The research baseline does not implement a production internet-scale volunteer mesh.
