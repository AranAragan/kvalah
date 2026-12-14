"""Independent float64 cross-check of one lab SGD step. No torch or autograd.

Shared wire validation and data definitions are the only imports from the
worker. This implementation computes the full-batch target directly and
also checks each shard, the exact reduction in FP32, and all lineage fields.
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "compute/python/kvalah_compute"))
from scratch042 import checkpoint, check, contexts, read

import numpy as np

MAX_ABS = 2e-6
MAX_RELATIVE_L2 = 2e-5
PARTS = {1: [0, 96], 2: [0, 64, 96], 3: [0, 48, 80, 96]}
GENESIS = "90da8ae9e028d23235a4b863a5e7078ab77887c7e6fd2947f65140b57164b7d1"


def matrices(x):
    return (x[:131072].reshape(128, 1024),
            x[131072:-32768].reshape(1024, 1024),
            x[-32768:].reshape(1024, 32))


def reference(weights, rows, backward):
    a, b, c = matrices(weights)
    # Index the four feature rows directly instead of materializing one-hot inputs.
    locations = rows + np.array([0, 32, 64, 96])
    h = np.tanh(a[locations].sum(axis=1))
    u = np.tanh(h @ b)
    scores = u @ c
    targets = rows[:, 0]
    index = np.arange(len(targets))
    logits = scores - scores.max(axis=1, keepdims=True)
    probability = np.exp(logits)
    probability /= probability.sum(axis=1, keepdims=True)
    loss = -np.log(probability[index, targets]).mean()
    check(np.isfinite(loss) and np.isfinite(scores).all(), "non-finite reference")
    if not backward:
        return dict(heldout=len(rows), correct=int((scores.argmax(axis=1) == targets).sum()),
                    mean_nll=float(loss))
    probability[index, targets] -= 1
    d = probability / len(rows)
    dc = u.T @ d
    du = (d @ c.T) * (1-u*u)
    db = h.T @ du
    dh = (du @ b.T) * (1-h*h)
    da = np.zeros_like(a)
    for position in range(4):
        np.add.at(da, locations[:, position], dh)
    return np.concatenate([da.ravel(), db.ravel(), dc.ravel()]), float(loss)


def compare(observed, expected):
    err = observed.astype(np.float64) - expected
    maximum = float(np.abs(err).max())
    relative = float(np.linalg.norm(err) / max(np.linalg.norm(expected), 1e-30))
    check(maximum <= MAX_ABS and relative <= MAX_RELATIVE_L2,
          f"oracle mismatch: max_abs {maximum}, relative_l2 {relative}")
    return dict(max_abs=maximum, relative_l2=relative)


def audit(parent_file, parent_pin, child_file, gradients):
    before, initial, parent = checkpoint(parent_file, parent_pin)
    step = before["round"]
    members = len(gradients)
    check(step < 4 and members in PARTS and (step != 0 or parent == GENESIS), "contract")
    child, actual, digest = checkpoint(child_file, None)
    check(child["round"] == step+1 and child["parent"] == parent and child["members"] == members,
          "child lineage")
    all_rows = [contexts(index) for index in range(5)]
    check(len(set(map(tuple, np.concatenate(all_rows)))) == 512, "repeated training or test context")
    x, valid = all_rows[step], all_rows[-1]
    check(x.shape == (96, 4) and valid.shape == (128, 4), "data boundary")
    weights = initial.astype(np.float64)
    expected, loss = reference(weights, x, True)
    accum = np.zeros_like(weights)
    checks = []
    cuts = PARTS[members]
    for slot, path in enumerate(gradients):
        meta, grad, receipt = read(path)
        start, end = cuts[slot:slot+2]
        check(meta["kind"] == "gradient" and meta["parent"] == parent and meta["round"] == step
              and meta["members"] == members and meta["slot"] == slot and meta["begin"] == start
              and meta["count"] == end-start and meta["receipts"] == []
              and child["receipts"][slot] == receipt, "wrong or stale shard")
        local, local_loss = reference(weights, x[start:end], True)
        checks.append(dict(slot=slot, samples=end-start, receipt=receipt, nll=local_loss,
                           **compare(grad, local)))
        accum += grad.astype(np.float64)*(end-start)
    reduced = accum / 96
    comparison = compare(reduced, expected)
    check((weights-reduced).astype("<f4").tobytes() == actual.tobytes(), "wrong SGD step")
    update = compare(weights-actual, expected)
    changed = [int(np.count_nonzero(m)) for m in matrices(initial-actual)]
    check(all(changed), "at least one weight matrix was frozen")
    return dict(oracle="numpy-float64-analytic-v1", parent=parent, digest=digest,
                round=step+1, members=members, parameters=len(weights), changed_by_matrix=changed,
                batch_nll=loss, shard_checks=checks, gradient=comparison, update=update,
                max_abs_limit=MAX_ABS, relative_l2_limit=MAX_RELATIVE_L2, exact_fp32_step=True,
                corpus=sha256(np.concatenate(all_rows).astype("u1").tobytes()).hexdigest(),
                before=reference(weights, valid, False),
                after=reference(actual.astype(np.float64), valid, False))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("parent", type=Path)
    parser.add_argument("pin")
    parser.add_argument("child", type=Path)
    parser.add_argument("gradients", nargs="+", type=Path)
    args = parser.parse_args()
    print(json.dumps(audit(args.parent, args.pin, args.child, args.gradients), allow_nan=False))
