# 04.2 · from-scratch synchronous SGD laboratory

This opt-in experiment separates full-parameter training from adapter
training. Run only under an approved, idle lab allocation. Each worker action
is one bounded CPU operation with one computational thread and no CUDA,
network or persistent service. External enrollment, admission and transfer
are required for a multi-host trial. The local regression exercises logical
partitions on one host. It cannot establish physical participation.

## Numerical contract

Inputs are four symbols from a 32-symbol alphabet. The target is the oldest
symbol, as in a periodic sequence of period four. Each input position is
balanced within groups of 32. Four disjoint training blocks contain 96
contexts each. Validation uses 128 separate contexts. An independent check
rejects any repeated context across the 512 rows. Free generation starts
from four held-out prefixes and feeds back each greedy prediction for 16
steps. Nothing constrains the generated symbols to the expected sequence.

One-hot features occupy 128 positions. Three dense matrices have shapes
128 × 1,024, 1,024 × 1,024 and 1,024 × 32. A tanh follows each hidden
projection. The model has 1,212,416 trainable FP32 entries, no biases,
pretrained parameters, adapters, frozen matrices or optimizer momentum.
The seed-derived integer mix and power-of-two scaling reproduce the initial
checkpoint. Its expected envelope digest is
`90da8ae9e028d23235a4b863a5e7078ab77887c7e6fd2947f65140b57164b7d1`.

Every participant differentiates mean cross-entropy at the same parent with
PyTorch autograd. The only permitted ordered partitions are 96, 64/32 and
48/32/16. With gradient gᵢ on nᵢ contexts, the Rust reducer computes

```text
g = sum(nᵢ × gᵢ) / 96
child = FP32(parent − g)
```

The learning rate is one. The reduction and subtraction use FP64.
Contributions must cover every assigned interval exactly once, in slot
order. Each JSON body carries base64 little-endian FP32 bytes, schema,
slot, range, parent, round and membership. The envelope digest covers
canonical compact JSON of the whole body. Each child records the ordered
contribution digests. The reducer publishes a new checkpoint path without
clobbering an existing file. An identical replay returns its existing
digest. A conflicting replay fails. Use one fixed destination per authorized
round and lineage, and pin the next round to the last accepted digest.

Digests provide integrity relative to a trusted pin. They do not authenticate
the sender. Keep an independently authorized mapping of physical host to
slot, validate the transport receipts, and keep the artifacts outside Git.
This offline experiment does not constitute a public distributed service.

## Reproduction

Build from `rust/`.

```text
cargo test --locked -p kvalah-coordinator --example scratch042
cargo build --locked -p kvalah-coordinator --example scratch042
```

Run the local one-process CPU regression from the project root with NumPy
and PyTorch available. The target directory should be a disposable lab
workspace with space for the temporary JSON packets.

```text
python -I -B scripts/lab/test_scratch042.py --reducer <scratch042> --temporary-root <isolated-directory>
```

For two authorized participants use the same
`compute/python/kvalah_compute/scratch042.py` on both hosts. The following
commands illustrate one step. Distribute the same verified parent to both
slots and return each gradient over the existing authenticated lab channel.
Run only the assigned gradient command on each participant.

```text
python -I -B scratch042.py init p0.json
python -I -B scratch042.py eval p0.json <initial-pin>
python -I -B scratch042.py grad p0.json <initial-pin> 2 0 g00.json
python -I -B scratch042.py grad p0.json <initial-pin> 2 1 g01.json
scratch042 p0.json <initial-pin> p1.json g00.json g01.json
python -I -B scripts/lab/oracle_scratch042.py p0.json <initial-pin> p1.json g00.json g01.json
python -I -B scratch042.py eval p1.json <verified-child-pin>
```

A published checkpoint is a candidate until it passes the independent oracle.
Compare the envelope digest returned by each worker to its corresponding
receipt. Repeating the reducer command checks idempotence. For resume, use
p1 and its verified digest as the next parent and fresh gradient and child
paths. Step four is terminal. There is no automatic training loop.

The oracle shares wire decoding and the deterministic corpus definition.
It independently implements FP64 indexed feature lookup, softmax derivatives,
both tanh derivatives and all three matrix gradients with NumPy. It checks
each local gradient, the global mean against a fresh unsharded gradient, and
the actual weight differences. Each comparison requires maximum absolute
error ≤ 2 × 10⁻⁶ and relative L2 ≤ 2 × 10⁻⁵. It also checks the exact FP32
child bytes obtained from the received gradients and reports changes by
matrix. FP32 rounding may leave some entries unchanged. The task measures
a simple synthetic copying rule. It provides no evidence of language model
quality, GPU speedup or generalization to natural language.
