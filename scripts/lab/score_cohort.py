"""Independently score the fixed synthetic routing test from --cohort-eval."""
import argparse
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import sys

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "compute/python/kvalah_compute"))
from cohort_data import benchmark, CODES

DATA = "596c3d860b02205f3d8d0ebb16b925f77304f571100619041b57793ece39efe9"
TARGETS = "22c80a52acc0fab680cd48e97ef948c2a0ef24eb2eff043e63cd231d3ccfe2a2"


def digest(rows):
    return sha256(json.dumps(rows, separators=(",", ":")).encode()).hexdigest()


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def score(report):
    check(report.get("evaluator") == "equal-length-fp16-v1", "re-evaluate with the unpadded evaluator")
    cases = benchmark()
    check(digest(cases) == DATA == report["dataset"], "wrong corpus")
    targets = report["targets"]
    check(digest(targets) == TARGETS, "unrecognized reference tokens")
    cases = cases[1152:]
    codes = {c: targets[next(i for i, row in enumerate(cases) if row[-1] == c)] for c in CODES}
    check(all(x == codes[row[-1]] for x, row in zip(targets[:752], cases)), "label mismatch")
    runs = report["runs"]
    check([r["seed"] for r in runs] == [39017, 39018, 39019], "three seeds required")
    check(len({r["child"] for r in runs}) == 3, "duplicate adapter")
    valid = slice(0, 240)
    test = slice(240, 752)
    control = slice(752, 864)

    def measure(answer):
        check(len(answer) == len(targets), "incomplete generation")
        check(all(1 <= len(row) <= 4 and all(type(t) is int and 0 <= t < 151936 for t in row)
                  and 151645 not in row[:-1] for row in answer), "invalid token trace")
        exact = np.array([x == y for x, y in zip(answer, targets)], dtype=float)
        confusion = {k: Counter() for k in CODES}
        for row, x in zip(cases[test], answer[test]):
            prediction = next((k for k in CODES if x == codes[k]), "invalid")
            confusion[row[-1]][prediction] += 1
        formatted = 512 - sum(row["invalid"] for row in confusion.values())
        per_class = [confusion[k][k] for k in CODES]
        return exact, dict(validation=int(exact[valid].sum()), test=int(exact[test].sum()),
                           control=int(exact[control].sum()), formatted=formatted,
                           correct_by_class=per_class, confusion=confusion)

    base, original = measure(report["base"])
    diffs = []
    results = []
    for row in runs:
        exact, metrics = measure(row["generated"])
        metrics.update(seed=row["seed"], reloaded=row["generated"] == row["reloaded"],
                       child=row["child"], adapter_file=row["file"])
        metrics["gain_pp"] = float((exact[test]-base[test]).mean()*100)
        metrics["control_drop_pp"] = float((base[control]-exact[control]).mean()*100)
        diffs.append(exact[test]-base[test])
        results.append(metrics)
    # Resample symptom families within each class. All three seeds share each
    # selected set of cases. Different wordings of a symptom stay together.
    difference = np.mean(diffs, axis=0)
    groups = []
    for label in CODES:
        symptoms = sorted({x[1] for x in cases[test] if x[-1] == label})
        check(len(symptoms) == 8, "test family count")
        groups.append([np.mean([diff for diff, x in zip(difference, cases[test]) if x[1] == s])
                       for s in symptoms])
    rng = np.random.default_rng(41041)
    means = np.mean([rng.choice(g, (20000, 8)).mean(axis=1) for g in groups], axis=0)
    lo, hi = np.percentile(100*means, [2.5, 97.5]).tolist()
    gain = float(100*difference.mean())
    gates = dict(gain=gain >= 5., lower_positive=lo > 0,
                 no_seed_loss=all(r["gain_pp"] >= 0 for r in results),
                 class_coverage=all(min(r["correct_by_class"]) > 0 for r in results),
                 format=all(r["formatted"]/512 >= .95 for r in results),
                 control=all(r["control_drop_pp"] <= 2 for r in results),
                 reload=all(r["reloaded"] for r in results))
    return dict(base=original, seeds=results, gain_pp=gain, ci95_pp=[lo, hi], gates=gates,
                passed=all(gates.values()), test_size=512, control_size=112, validation_size=240)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("evaluation", type=Path)
    args = parser.parse_args()
    print(json.dumps(score(json.loads(args.evaluation.read_bytes())), indent=2))
