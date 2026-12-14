"""One bounded lab action for the 04.2 from-scratch experiment.

Only launch inside an approved, idle lab allocation. No network, external
dataset, GPU access, optimizer state, persistent process or training loop.
The separate Rust reducer owns the barrier and checkpoint publication.
"""
import argparse
import base64
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import time

for _var in ("OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS", "VECLIB_MAXIMUM_THREADS",
             "NUMEXPR_NUM_THREADS", "BLIS_NUM_THREADS"):
    os.environ[_var] = "1"

import numpy as np

SCHEMA = "kvalah-scratch/042-copy4-sgd-v1"
SHAPES = ((128, 1024), (1024, 1024), (1024, 32))
PARAMS = sum(m*n for m, n in SHAPES)
SPLITS = {1: (96,), 2: (64, 32), 3: (48, 32, 16)}
ALPHABET = "abcdefghijklmnopqrstuvwxyz234567"
HEX = re.compile(r"[a-f0-9]{64}")


def check(ok, message):
    if not ok:
        raise ValueError(message)


def encode(x):
    return json.dumps(x, separators=(",", ":"), sort_keys=True, allow_nan=False).encode("ascii")


def packet(kind, flat, step=0, parent="", members=0, slot=0):
    check(flat.shape == (PARAMS,) and np.isfinite(flat).all() and np.max(np.abs(flat)) <= 8, "payload")
    begin = sum(SPLITS[members][:slot]) if members else 0
    count = SPLITS[members][slot] if members else 0
    body = dict(begin=begin, count=count, kind=kind, members=members, parent=parent,
                payload=base64.b64encode(flat.astype("<f4").tobytes()).decode("ascii"),
                receipts=[], round=step, schema=SCHEMA, slot=slot)
    return dict(body=body, digest=sha256(encode(body)).hexdigest())


def publish(path, value):
    with path.open("xb") as file:
        file.write(encode(value))
        file.flush()
        os.fsync(file.fileno())


def read(path, pin=None):
    check(path.is_file() and not path.is_symlink() and path.stat().st_size <= 7_000_000, "file")
    with path.open("rb") as file:
        raw = file.read(7_000_001)
    check(len(raw) <= 7_000_000, "oversize packet")
    envelope = json.loads(raw)
    check(set(envelope) == {"digest", "body"} and encode(envelope) == raw, "non-canonical packet")
    body = envelope["body"]
    check(set(body) == {"begin", "count", "kind", "members", "parent", "payload", "receipts",
                        "round", "schema", "slot"} and body["schema"] == SCHEMA, "schema")
    check(all(type(body[k]) is int for k in ("begin", "count", "members", "round", "slot"))
          and 0 <= body["round"] <= 4 and 0 <= body["members"] <= 3, "bounds")
    digest = sha256(encode(body)).hexdigest()
    check(digest == envelope["digest"] and (pin is None or pin == digest), "wrong digest")
    flat = np.frombuffer(base64.b64decode(body["payload"], validate=True), dtype="<f4")
    check(flat.size == PARAMS and np.isfinite(flat).all() and np.max(np.abs(flat)) <= 8, "payload")
    return body, flat, digest


def checkpoint(path, pin):
    body, flat, digest = read(path, pin)
    check(body["kind"] == "checkpoint" and body["slot"] == body["begin"] == body["count"] == 0,
          "expected checkpoint")
    if body["round"] == 0:
        check(body["members"] == 0 and body["parent"] == "" and body["receipts"] == []
              and np.array_equal(flat, initialize()), "wrong genesis")
    else:
        receipts = body["receipts"]
        check(HEX.fullmatch(body["parent"]) and isinstance(receipts, list)
              and 1 <= body["members"] == len(receipts) == len(set(receipts))
              and all(HEX.fullmatch(x) for x in receipts), "missing lineage")
    return body, flat, digest


def initialize():
    # Fixed integer mix followed by exact power-of-two scaling. Every run
    # starts with the same FP32 bytes, independently of torch's random seed.
    x = np.arange(PARAMS, dtype=np.uint32) + np.uint32(42042)
    x ^= x >> 16
    x *= np.uint32(0x7FEB352D)
    x ^= x >> 15
    x *= np.uint32(0x846CA68B)
    x ^= x >> 16
    flat = ((x & 65535).astype(np.float32) - 32768) / np.float32(524288)
    flat[:128*1024] *= 4
    return flat


def contexts(block):
    # Three balanced batches of 32 for each training step, then a separate
    # four-batch holdout. Each context extends by repeating its oldest symbol.
    check(0 <= block <= 4, "block")
    records = []
    for group in range(4 if block == 4 else 3):
        cols = []
        for pos in range(4):
            def key(i):
                return sha256(f"copy4/{block}/{group}/{pos}/{i}".encode()).digest()
            cols.append(sorted(range(32), key=key))
        records.extend(zip(*cols))
    return np.array(records, dtype=np.int64)


def torch_cpu():
    import torch
    torch.set_num_threads(1)
    torch.set_num_interop_threads(1)
    torch.use_deterministic_algorithms(True)
    return torch


def forward(torch, x, weights):
    a, b, c = weights
    inputs = torch.nn.functional.one_hot(x, 32).flatten(1).to(torch.float32)
    return ((inputs @ a).tanh() @ b).tanh() @ c


def tensors(torch, flat):
    return torch.from_numpy(flat.copy()).split([m*n for m, n in SHAPES])


def gradient(torch, flat, rows):
    weights = [x.reshape(shape).requires_grad_() for x, shape in zip(tensors(torch, flat), SHAPES)]
    inputs = torch.from_numpy(rows)
    logits = forward(torch, inputs, weights)
    loss = torch.nn.functional.cross_entropy(logits, inputs[:, 0], reduction="mean")
    check(torch.isfinite(loss).item(), "nonfinite loss")
    loss.backward()
    grad = np.concatenate([w.grad.detach().numpy().reshape(-1) for w in weights])
    return grad, loss.item()


def evaluate(torch, flat):
    weights = [x.view(shape) for x, shape in zip(tensors(torch, flat), SHAPES)]
    rows = torch.from_numpy(contexts(4))
    logits = forward(torch, rows, weights)
    score = torch.nn.functional.cross_entropy(logits, rows[:, 0], reduction="mean")
    check(torch.isfinite(score).item(), "nonfinite evaluation")
    prefix = rows[:4].clone()
    outputs = []
    for _ in range(16):
        z = forward(torch, prefix, weights)
        check(torch.isfinite(z).all().item(), "nonfinite generation")
        token = z.argmax(1, keepdim=True)
        outputs.append(token)
        prefix = torch.cat((prefix[:, 1:], token), 1)
    def text(ids):
        return "".join(ALPHABET[i] for i in ids)
    samples = [dict(prompt=text(source), generated=text(generated))
               for source, generated in zip(rows[:4].tolist(), torch.cat(outputs, 1).tolist())]
    return dict(heldout=128, correct=int((logits.argmax(1) == rows[:, 0]).sum()),
                mean_nll=score.item(), greedy=samples)


def main():
    parser = argparse.ArgumentParser()
    modes = parser.add_subparsers(dest="action", required=True)
    modes.add_parser("init").add_argument("out", type=Path)
    grad = modes.add_parser("grad")
    for p in (grad, modes.add_parser("eval")):
        p.add_argument("checkpoint", type=Path)
        p.add_argument("pin")
    grad.add_argument("members", type=int, choices=(1, 2, 3))
    grad.add_argument("slot", type=int, choices=(0, 1, 2))
    grad.add_argument("out", type=Path)
    args = parser.parse_args()
    start = time.monotonic_ns()
    report = dict(action=args.action, parameters=PARAMS, schema=SCHEMA)
    if args.action == "init":
        value = packet("checkpoint", initialize())
        publish(args.out, value)
        report.update(round=0, digest=value["digest"])
    else:
        body, flat, pin = checkpoint(args.checkpoint, args.pin)
        step = body["round"]
        torch = torch_cpu()
        report.update(round=step, backend="torch-cpu", torch=torch.__version__, checkpoint=pin)
        if args.action == "grad":
            check(step < 4 and args.slot < args.members, "assignment")
            plan = SPLITS[args.members]
            begin, count = sum(plan[:args.slot]), plan[args.slot]
            batch = contexts(step)[begin:begin+count]
            before = time.monotonic_ns()
            grad, loss = gradient(torch, flat, batch)
            kernel = time.monotonic_ns()-before
            value = packet("gradient", grad, step, pin, args.members, args.slot)
            publish(args.out, value)
            report.update(begin=begin, samples=count, slot=args.slot, members=args.members,
                          loss=loss, forward_backward_ns=kernel, digest=value["digest"])
        else:
            report.update(evaluate(torch, flat))
    report.update(action_ns=time.monotonic_ns()-start)
    print(json.dumps(report, allow_nan=False))


if __name__ == "__main__":
    main()
