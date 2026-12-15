"""Counterbalanced A-E study. Reads sanitized counters only, never calls a provider."""
import json
import sys
from collections import Counter
from pathlib import Path
from paired_usage import measure, count, unique, check

ARMS = "ABCDE"


def study(rows):
    groups, receipts, origins = {}, set(), set()
    volume, results = {a: Counter() for a in ARMS}, {}
    for row in rows:
        arm, order = row["arm"], row["order"]
        check(arm in list(ARMS) and sorted(order) == list(ARMS), "arm or ordering")
        group = groups.setdefault(row["pair"], {})
        check(arm not in group, "duplicate trial")
        group[arm] = row
        origins.add(row["kind"])
        for turn in row["turns"]:
            rid = turn["receipt"]
            check(rid not in receipts, "cross-arm receipt replay")
            receipts.add(rid)
        for field in ("wireBytes", "handoffs", "retryCount", "verificationCalls"):
            volume[arm][field] += count(row[field])
        # Charge the actual serialized envelope once. Both representations
        # are reported separately, they are already part of wireBytes.
        for field in ("structuredBytes", "textBytes"):
            volume[arm][field] += count(row[field])
        check(row["structuredBytes"] + row["textBytes"] <= row["wireBytes"], "invalid framing")
    check(len(origins) == 1 and groups, "missing or mixed receipt origins")
    for arm in ARMS[1:]:
        comparisons = []
        for group in groups.values():
            check(set(group) == set(ARMS), "missing trial")
            order = group["A"]["order"]
            check(group[arm]["order"] == order, "mismatched trial order")
            pair_order = "AB" if order.index("A") < order.index(arm) else "BA"
            comparisons.extend([dict(group["A"], arm="baseline", order=pair_order),
                                dict(group[arm], arm="variant", order=pair_order)])
        results[arm] = measure(comparisons)
    return {"status": "CLOUD_TOKEN_SAVINGS_NOT_MEASURED" if "synthetic" in origins else "REPORTED_USAGE",
            "cohorts": len(groups), "traffic": volume, "comparisonsWithA": results,
            "avoidedLocalCallsVsD": {arm: results["D"]["totals"]["variant"]["local_calls"]
                                    - results[arm]["totals"]["variant"]["local_calls"] for arm in "BCE"}}


if __name__ == "__main__":
    with Path(sys.argv[1]).open(encoding="utf-8") as f:
        print(json.dumps(study(json.loads(line, object_pairs_hook=unique) for line in f), sort_keys=True))
