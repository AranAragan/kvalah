"""Freeze a counterbalanced, offline A-E plan and check later token receipts.

No network access or provider integration. Supply exactly this protocol to
the collector. Numbers in signed billing exports must be checked separately.
"""
import argparse
import hashlib
import json
from pathlib import Path

from paired_study import ARMS, study
from paired_usage import unique, check

ENGINES = dict(zip(ARMS, ["raw source", "local paths", "symbolic", "local model", "remote"]))
ORDERS = ["ABDEC", "BCEAD", "CDABE", "DEBCA", "EACDB"]


def sha(data):
    return hashlib.sha256(data.encode("utf-8")).hexdigest()


def protocol(config):
    check(len(config) == 64 and all(c in "0123456789abcdef" for c in config), "configuration SHA")
    rows = []
    # Both directions of a balanced Latin square, each ordered pair twice.
    for i, order in enumerate(ORDERS + [s[::-1] for s in ORDERS]):
        title = f"JP-{411+i}"
        query = f"What is the owner of record {title}?"
        corpus = f"Record {title}0 owner: Quinn.\nRecord {title} owner: North{i}.\n"
        rows.append(dict(pair=f"economy-{i}", configuration=config, order=order,
                         text=corpus, snapshot=sha(corpus), task=sha(query), question=query,
                         expected=f"Record {title} owner: North{i}."))
    return rows


def check_receipts(config, records):
    rows = list(records)
    expected = [(p, arm) for p in protocol(config) for arm in p["order"]]
    check(len(rows) == len(expected), "requires 50 measured trials")
    for (plan, arm), actual in zip(expected, rows):
        check(actual["arm"] == arm and all(
            actual[key] == plan[key] for key in ["pair", "order", "snapshot", "task", "configuration"]
        ), "trial drift")
        check(actual["kind"] == "usage", "missing provider usage")
        check(actual["quality"] != "correct" or actual["answerSha"] == sha(plan["expected"]),
              "wrong answer marked correct")
    return study(rows)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("configuration", help="SHA-256 of the common preregistered experiment")
    cli.add_argument("--usage", type=Path)
    args = cli.parse_args()
    if args.usage:
        with args.usage.open(encoding="utf8") as file:
            result = check_receipts(args.configuration, (json.loads(s, object_pairs_hook=unique) for s in file))
    else:
        result = {"status": "NOT_MEASURED", "engines": ENGINES, "trials": protocol(args.configuration)}
    print(json.dumps(result, sort_keys=True))
