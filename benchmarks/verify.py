import argparse
import csv
import hashlib
import json
import re
from collections import Counter
from pathlib import Path


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def compare_csv(csv_path, entries):
    with csv_path.open(encoding="utf-8", newline="") as handle:
        reader = csv.DictReader(handle)
        csv_entries = list(reader)
    fields = {field for entry in entries for field in entry}
    check(set(reader.fieldnames or ()) == fields, f"CSV fields differ in {csv_path}")
    check(len(csv_entries) == len(entries), f"CSV row count differs in {csv_path}")
    for line, (written, source) in enumerate(zip(csv_entries, entries), 2):
        for field in fields:
            value = source.get(field)
            raw = written[field]
            actual = raw if isinstance(value, str) or value is None else json.loads(raw)
            expected = "" if value is None else value
            check(actual == expected, f"CSV and JSONL differ in {csv_path}:{line} field {field}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("results", nargs="?", type=Path, default=Path(__file__).resolve().parent / "results")
    args = parser.parse_args()
    summary = json.loads((args.results / "summary.json").read_text(encoding="utf-8"))
    seen = {}
    for source in sorted(args.results.glob("*.jsonl")):
        raw = source.read_bytes()
        entries = [json.loads(row) for row in raw.splitlines() if row]
        entry = summary["datasets"].get(source.stem)
        check(entry and entry["sha256"] == hashlib.sha256(raw).hexdigest() and entry["n"] == len(entries),
              f"Missing or stale summary entry for {source}")
        compare_csv(source.with_suffix(".csv"), entries)
        seen[source.stem] = entries
    check(set(seen) == set(summary["datasets"]), "Summary and raw result files differ")

    if local := seen.get("hybrid-local-batched"):
        selected = [row for row in local if row.get("arm") == "local-only" and row["classification"] == "MEASURED"]
        by_case = Counter(row["scenario"] for row in selected)
        settings = summary["local_batched"]
        totals = [sum(row["local"][direction] for row in selected) for direction in ("input", "output")]
        check(len(selected) == settings["n"] and len(by_case) == settings["scenarios"]
              and sorted(set(by_case.values())) == settings["repeats_per_scenario"]
              and sum(row["accepted"] for row in selected) == settings["accepted"]
              and totals == [settings["total_api_input_tokens"], settings["total_api_output_tokens"]],
              "Local Only aggregate differs from the individual results")

    relative = Path(__file__).resolve().parent
    for report in (relative / "reports").glob("*.md"):
        for link in re.findall(r"\]\(([^)]+)\)", report.read_text(encoding="utf-8")):
            if "://" not in link:
                target = link.split("#")[0]
                check(not target or (report.parent / target).exists(), f"Broken link in {report.name}: {link}")
    print(f"Verified {len(seen)} CSV/JSONL pairs, summary hashes, Local Only aggregates and report links")


if __name__ == "__main__":
    main()
