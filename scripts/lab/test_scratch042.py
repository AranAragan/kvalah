"""Opt-in single-threaded CPU regression. Only logical shards, no networking."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import oracle_scratch042 as oracle
import scratch042 as worker
import numpy as np


def exercise(reducer, root):
    torch = worker.torch_cpu()
    root = Path(root)
    genesis = root / "start.json"
    worker.publish(genesis, worker.packet("checkpoint", worker.initialize()))
    records = []

    def reduce(parent, pin, child, grads, fail=False):
        result = subprocess.run([str(reducer), str(parent), pin, str(child), *map(str, grads)],
                                timeout=45, capture_output=True)
        if fail:
            worker.check(result.returncode != 0, "accepted a rejected submission")
            return
        result.check_returncode()
        return json.loads(result.stdout)

    def advance(source, pin, members):
        meta, weights, _ = worker.checkpoint(source, pin)
        step = meta["round"]
        path = root / f"r{step}-n{members}.json"
        grads, begin = [], 0
        for slot, n in enumerate(worker.SPLITS[members]):
            shard = worker.contexts(step)[begin:begin+n]
            grad, _ = worker.gradient(torch, weights, shard)
            packet = worker.packet("gradient", grad, step, pin, members, slot)
            output = root / f"r{step}-n{members}-s{slot}.json"
            worker.publish(output, packet)
            grads.append(output)
            begin += n
        first = reduce(source, pin, path, grads)
        worker.check(first["replay"] is False, "unexpected replay")
        report = oracle.audit(source, pin, path, grads)
        worker.check(first["digest"] == report["digest"], "receipt mismatch")
        if members == 2:
            replay = reduce(source, pin, path, grads)
            worker.check(replay["replay"] is True and replay["digest"] == first["digest"], "bad replay")
            reduce(source, pin, path, grads[:1], True)
            reduce(source, pin, path, grads[::-1], True)
            reduce(source, pin, path, [grads[0], grads[0]], True)
            reduce(path, report["digest"], root/"stale.json", grads, True)
            worker.check(not (root/"stale.json").exists(), "stale output created")
            report.update(replay=True, rejected=["partial", "wrong order", "duplicate", "stale"])
        records.append(report)
        return path, report["digest"]

    branches = [advance(genesis, oracle.GENESIS, n) for n in (1, 2, 3)]
    weights = [worker.checkpoint(path, pin)[1] for path, pin in branches]
    deviation = [float(np.abs(weights[0]-x).max()) for x in weights[1:]]
    worker.check(max(deviation) <= oracle.MAX_ABS, "participant partition changed SGD")
    resumed, pin = advance(*branches[1], 2)
    _, final, _ = worker.checkpoint(resumed, pin)
    heldout = worker.evaluate(torch, final)
    worker.check(records[-1]["after"]["correct"] == heldout["correct"]
                 and abs(records[-1]["after"]["mean_nll"]-heldout["mean_nll"]) < 1e-5, "heldout disagreement")
    return dict(scope="single CPU, logical shards", torch=torch.__version__, numpy=np.__version__,
                reducer_sha256=sha256(reducer.read_bytes()).hexdigest(),
                first_step_max_abs_vs_single=deviation, audits=records, resumed_validation=heldout)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--reducer", type=Path, required=True)
    parser.add_argument("--temporary-root", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=args.temporary_root) as tmp:
        print(json.dumps(exercise(args.reducer.resolve(strict=True), tmp), allow_nan=False, indent=2))
