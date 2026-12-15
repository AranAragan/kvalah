"""Read-only, run-specific replay audit of the two-host 04.2 copy4 trial.

Provide --packets for the 7 local full-size packets and --evidence for the
12 small reports. Never executes worker code, opens a device profile or
calls a remote endpoint. The exact measured checkpoint pins are fixed here.
"""
import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import oracle_scratch042 as oracle
import scratch042 as wire
import numpy as np

PINS = (oracle.GENESIS,
        "41f1862c8b9a6505ff58e484204a28c6a3d46e15828cb6081035c032cab8961a",
        "286d8044e35c73b5fca931898a0e8b3029d4d794ea63a2e380c3945acd342813")
CORPUS = "6a5553501e59eac3630b7eaf860b8636e05133092bfdab3b228ee862363c93ef"
HOSTS = (("msi", "2.11.0+cu128", 0, 64), ("mac", "2.11.0", 64, 32))


def require(ok, field):
    if not ok:
        raise ValueError(f"scratch chain mismatch at {field}")


def unique(items):
    result = dict(items)
    require(len(items) == len(result), "duplicate report field")
    return result


def same(actual, expected, field):
    require(type(actual) is type(expected), field)
    if isinstance(expected, dict):
        require(actual.keys() == expected.keys(), field)
        for key in expected:
            same(actual[key], expected[key], field+"."+key)
    elif isinstance(expected, list):
        require(len(actual) == len(expected), field)
        for idx, (left, right) in enumerate(zip(actual, expected)):
            same(left, right, f"{field}.{idx}")
    elif isinstance(expected, float):
        require(math.isfinite(actual) and math.isclose(actual, expected, rel_tol=1e-10, abs_tol=1e-12), field)
    else:
        require(actual == expected, field)


def check_worker(receipt, step, slot, shard):
    host, torch, begin, count = HOSTS[slot]
    duration = receipt["action_ns"]
    compute = receipt["forward_backward_ns"]
    require(type(duration) is int and type(compute) is int and duration >= compute > 0, "worker time")
    loss = receipt["loss"]
    require(type(loss) is float and abs(loss-shard["nll"]) <= 2e-6, "worker loss")
    same(receipt, dict(action="grad", parameters=1212416, schema=wire.SCHEMA, round=step,
                       backend="torch-cpu", torch=torch, checkpoint=PINS[step], begin=begin,
                       samples=count, slot=slot, members=2, loss=loss, forward_backward_ns=compute,
                       digest=shard["receipt"], action_ns=duration), host)


def generate(flat):
    # Independent recursive decoding. Use no labels or generated reference
    # characters as inputs after the original four-symbol prompt.
    a, b, c = oracle.matrices(flat.astype(np.float64))
    alphabet = "abcdefghijklmnopqrstuvwxyz234567"
    prompts = wire.contexts(4)[:4].copy()
    history = prompts.copy()
    minimum_margin = float("inf")
    for _ in range(16):
        ix = history[:, -4:] + np.arange(4)*32
        logits = np.tanh(np.tanh(a[ix].sum(axis=1)) @ b) @ c
        require(np.isfinite(logits).all(), "greedy finite")
        ordered = np.sort(logits, axis=1)
        minimum_margin = min(minimum_margin, float(np.min(ordered[:, -1]-ordered[:, -2])))
        history = np.column_stack((history, np.argmax(logits, axis=1)))
    outputs = [dict(prompt="".join(alphabet[j] for j in row[:4]),
                    generated="".join(alphabet[j] for j in row[4:])) for row in history]
    return outputs, minimum_margin


def verify(packets, evidence):
    hashes = {}

    def report(name):
        p = evidence / f"{name}.json"
        require(p.is_file() and not p.is_symlink() and p.stat().st_size <= 32768, name)
        obj = json.loads(p.read_bytes(), object_pairs_hook=unique)
        hashes[name] = sha256(wire.encode(obj)).hexdigest()
        return obj

    init = report("init")
    require(type(init["action_ns"]) is int and init["action_ns"] > 0, "initialization")
    same(init, dict(action="init", parameters=1212416, schema=wire.SCHEMA, round=0,
                    digest=PINS[0], action_ns=init["action_ns"]), "init")
    steps = []
    previous = None
    for step in (0, 1):
        parent = packets / f"p{step}.json"
        child = packets / f"p{step+1}.json"
        grads = [packets / f"g{step}-{slot}.json" for slot in (0, 1)]
        measured = oracle.audit(parent, PINS[step], child, grads)
        require(measured["digest"] == PINS[step+1] and measured["corpus"] == CORPUS, "pinned lineage")
        same(report(f"oracle{step+1}"), measured, f"oracle{step+1}")
        if previous is not None:
            same(measured["before"], previous, "resume")
        previous = measured["after"]
        receipts = []
        for slot, shard in enumerate(measured["shard_checks"]):
            check_worker(report(f"{HOSTS[slot][0]}{step}"), step, slot, shard)
            receipts.append(shard["receipt"])
        require(len(set(receipts)) == 2, "duplicate slot")
        for label in ("commit", "replay"):
            expected = dict(parent=PINS[step], digest=PINS[step+1], round=step+1, members=2,
                            parameters=1212416, receipts=receipts, replay=label == "replay")
            same(report(f"{label}{step+1}"), expected, label)
        steps.append(dict(round=step+1, parent=PINS[step], digest=PINS[step+1],
                          gradient_digests=receipts, replay_matches=True, exact_fp32_step=True,
                          changed_by_matrix=measured["changed_by_matrix"],
                          changed=sum(measured["changed_by_matrix"]),
                          max_local_abs=max(x["max_abs"] for x in measured["shard_checks"]),
                          gradient=measured["gradient"], update=measured["update"],
                          before=measured["before"], after=measured["after"]))

    _, flat, _ = wire.checkpoint(packets / "p2.json", PINS[-1])
    samples, margin = generate(flat)
    final = report("eval")
    require(type(final["action_ns"]) is int and final["action_ns"] > 0, "evaluation time")
    require(type(final["mean_nll"]) is float and abs(final["mean_nll"]-previous["mean_nll"]) <= 2e-6,
            "evaluation loss")
    same(final, dict(action="eval", parameters=1212416, schema=wire.SCHEMA, round=2, backend="torch-cpu",
                     torch=HOSTS[0][1], checkpoint=PINS[2], heldout=128, correct=previous["correct"],
                     mean_nll=final["mean_nll"], greedy=samples, action_ns=final["action_ns"]), "eval")
    return dict(schema="scratch042-chain-audit-v1", corpus=CORPUS, steps=steps,
                canonical_report_sha256=hashes, full_packets_verified=7, reports_verified=len(hashes),
                worker_reports=[dict(label=name, slot=i, backend="torch-cpu", torch=version,
                                     samples_per_step=n) for i, (name, version, _, n) in enumerate(HOSTS)],
                greedy_matching_tokens=64, greedy_minimum_top2_gap=margin, greedy=samples,
                scope="Numerical lineage and agreement with supplied lab reports. "
                      "Unsigned reports cannot independently attest host identity, concurrency or elapsed time.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--packets", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    print(json.dumps(verify(args.packets, args.evidence), allow_nan=False, indent=2))
