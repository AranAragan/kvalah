"""Offline paired scorer. Use after all four local prediction traces are locked.

The owner must supply an independent hash of the result lock. Never sign or
learn a pin from the candidate inputs here. A single scored cohort is required.
"""
from pathlib import Path
import hashlib
import json
import math
import sys
import numpy as np


def require(ok):
    if not ok:
        raise ValueError("unverified paired comparison")


def unique(pairs):
    value = dict(pairs)
    require(len(pairs) == len(value))
    return value


def read(path, expected):
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == expected)
    return json.loads(data, object_pairs_hook=unique)


def paired(x, y, gold, samples):
    before, after = x == gold, y == gold
    fixed, lost = int((~before & after).sum()), int((before & ~after).sum())
    delta = after.astype(int) - before.astype(int)
    lower, upper = np.percentile(delta[samples].mean(axis=1), [2.5, 97.5])
    return dict(fixed=fixed, lost=lost, net=fixed-lost, accuracy_delta=float(delta.mean()),
                paired_95=[float(lower), float(upper)])


def decide(row, mode):
    v = row["logits"][mode]
    require(len(v) == 4 and all(type(s) in (int, float) and math.isfinite(s) for s in v))
    return int(np.argmax(v))


def timing(values):
    ordered = sorted(values)
    require(len(values)>0 and all(type(t) is int and t>0 for t in values))
    return {"n":len(values),"p50_us":ordered[math.ceil(len(values)*.5)-1],
            "p95_us":ordered[math.ceil(len(values)*.95)-1]}


def score(root, freeze, pin):
    plan = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
    inputs = read(root/"evidence/arc-a.json","2640ee16cb90ca9e93a1a0fc38b77446b240753338966c78a4313e7938ca487b")
    lock = read(freeze,pin)
    require(isinstance(lock,dict) and set(lock)=={"plan","split","donor","target"})
    require(lock["plan"] == plan == inputs["protocol"] and lock["split"] == "test")
    ids = [r["hash"] for r in read(root/"vault/arc-a/test/inputs.json",inputs["counts"]["test"]["inputs"])]
    require(len(ids) == len(set(ids)) == 128)
    choices, elapsed = {}, {}
    for stage,modes in (("donor",("donor",)),("target",("base","matched","memory","permuted"))):
        trace = read(freeze.parent / (stage + ".json"),lock[stage])
        require(isinstance(trace,dict) and set(trace) == set(ids))
        require(all(set(v["logits"])==set(modes) for v in trace.values()))
        for mode in modes:
            choices[mode] = np.array([decide(trace[key], mode) for key in ids])
        elapsed[stage]=timing([trace[key]["joint_us"] for key in ids])
    # Truth enters only after all rows have predictions, in the same order.
    truth = read(root/"vault/arc-a/test/labels.json",inputs["counts"]["test"]["labels"])
    require(ids == [r["hash"] for r in truth])
    gold = np.array([r["label"] for r in truth])
    require(min(gold)>=0 and max(gold)<4)
    samples = np.random.default_rng(39017).integers(0,len(ids),size=(10000,len(ids)))
    result = {k:dict(correct=int((v==gold).sum()),accuracy=float((v==gold).mean()),
                confusion=np.bincount(4*gold + v,minlength=16).reshape(4,4).tolist()) for k,v in choices.items()}
    diffs = {k:paired(choices[k], choices["memory"], gold, samples) for k in ("base","permuted","matched")}
    donor_only = (choices["donor"]==gold)&(choices["base"]!=gold)
    recovery = {"recovered":int((donor_only & (choices["memory"]==gold)).sum()),"possible":int(donor_only.sum())}
    return dict(n=len(ids),pilot_only=True,known_pretraining_overlap="UNKNOWN",scores=result,
                comparisons=diffs,recovery=recovery,elapsed_joint_only=elapsed,
                pilot_advantage=all(v["paired_95"][0]>0 for v in diffs.values()),
                physical_distributed_not_verified_here=True)


if __name__=="__main__":
    print(json.dumps(score(Path(sys.argv[1]),Path(sys.argv[2]),sys.argv[3]),allow_nan=False,indent=2))
