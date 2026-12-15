"""Offline paired accounting. No network, token estimation, or prompt logging."""
import argparse
import json
import re
from collections import Counter
from pathlib import Path

INPUT = "source schema arguments response verification retry other".split()
LOCAL = "calls input output".split()


def check(condition, message):
    if not condition:
        raise ValueError(message)


def count(x):
    check(type(x) is int and 0 <= x < 2**53, "invalid counter")
    return x


def unique(pairs):
    data = dict(pairs)
    check(len(data) == len(pairs), "duplicate JSON key")
    return data


def measure(records):
    pairs, receipt_ids, kinds = {}, set(), set()
    for row in records:
        k, arm, kind = row["pair"], row["arm"], row["kind"]
        check(re.fullmatch(r"[A-Za-z0-9_-]{1,80}", k), "invalid pair")
        check(arm in ("baseline", "variant"), "invalid arm")
        check(kind in ("synthetic", "usage"), "invalid origin")
        kinds.add(kind)
        pair = pairs.setdefault(k, {})
        check(arm not in pair, "duplicate arm")
        check(row["quality"] in ("correct", "incorrect", "abstained"), "unknown verdict")
        check(row["order"] in ("AB", "BA"), "invalid order")
        digest = tuple(row[f] for f in ["snapshot", "task", "configuration"])
        check(all(re.fullmatch("[a-f0-9]{64}", h) for h in digest), "missing SHA-256")
        check(row["turns"] and set(row["local"]) == set(LOCAL), "incomplete accounting")
        totals = Counter({"local_" + key: count(v) for key, v in row["local"].items()})
        totals["wallMs"] = count(row["wallMs"])
        for t in row["turns"]:
            rid = t["receipt"]
            check(re.fullmatch("[a-f0-9]{64}", rid) and rid not in receipt_ids, "invalid receipt")
            receipt_ids.add(rid)
            n, c, o = (count(t[key]) for key in ("input", "cached", "output"))
            check(c <= n and set(t["breakdown"]) == set(INPUT), "cached subset or categories")
            check(sum(map(count, t["breakdown"].values())) == n, "input partition mismatch")
            totals.update(t["breakdown"])
            totals.update(input=n, cached=c, uncached=n-c, output=o, turns=1)
        if arm == "baseline":
            check(totals["source"] > 0 and sum(row["local"].values()) == 0, "invalid baseline")
        else:
            check(totals["arguments"] > 0 and totals["response"] > 0, "missing tool exchange")
        pair[arm] = (digest, row["order"], row["quality"], totals)
    check(len(kinds) <= 1, "mixed usage and fixtures")
    if not pairs:
        return {"status": "NOT_MEASURED", "pairs": 0}
    results = []
    summary = {arm: Counter() for arm in ["baseline", "variant"]}
    quality = {arm: Counter() for arm in summary}
    for k, arms in pairs.items():
        check(set(arms) == set(summary), "incomplete pair")
        a, b = arms["baseline"], arms["variant"]
        check(a[:2] == b[:2], "different source, task, settings, or order")
        for arm, (_, _, verdict, values) in arms.items():
            quality[arm][verdict] += 1
            summary[arm].update(values)
        results.append({"pair": k, "order": a[1], "correctBoth": a[2] == b[2] == "correct",
                        "quality": [a[2], b[2]], "baseline": a[3], "variant": b[3],
                        "baselineMinusVariant": {f: a[3][f]-b[3][f] for f in a[3]}})
    return {"status": "SYNTHETIC" if "synthetic" in kinds else "REPORTED_USAGE",
            "pairs": len(pairs), "totals": summary, "quality": quality, "results": results}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("receipts", type=Path)
    with cli.parse_args().receipts.open(encoding="utf-8") as source:
        print(json.dumps(measure(json.loads(line, object_pairs_hook=unique)
                                 for line in source if line.strip()), sort_keys=True))
