"""Twenty paired signed 32 MiB receives using the frozen source and candidate."""

import argparse
import asyncio
import hashlib
import importlib.util
import json
from pathlib import Path
import statistics
import tempfile
from types import SimpleNamespace


def load_harness():
    spec = importlib.util.spec_from_file_location(
        "transfer_harness", Path(__file__).with_name("net-resilience.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


async def pairs(args, work):
    harness = load_harness()
    payload = work / "fixture"
    payload.mkdir()
    args.output.mkdir()
    setup = await harness.spawn(args.baseline, "prepare", payload, 32,
                                stdout=asyncio.subprocess.PIPE)
    prepared, _ = await asyncio.wait_for(setup.communicate(), 30)
    if setup.returncode:
        raise RuntimeError("fixture generation failed")

    async def collect(process, name, initial):
        with (args.output / f"server-{name}.log").open("wb") as log:
            log.write(initial)
            while line := await process.stdout.readline():
                log.write(line)

    processes = {}
    try:
        for name in ("baseline", "candidate"):
            binary = getattr(args, name)
            log = (args.output / f"server-{name}.stderr").open("wb")
            with log:
                process = await harness.spawn(binary, "serve", payload, args.certs, 0,
                                              stdin=asyncio.subprocess.PIPE,
                                              stdout=asyncio.subprocess.PIPE, stderr=log)
            processes[name] = (process, None, None)
            first = await asyncio.wait_for(process.stdout.readline(), 15)
            origin = json.loads(first)["origin"]
            processes[name] = (process, origin, asyncio.create_task(collect(process, name, first)))

        results = []
        fixture = json.loads(prepared)
        for index in range(-1, 20):
            order = ("baseline", "candidate") if index % 2 == 0 else ("candidate", "baseline")
            current = {"pair": index, "order": list(order)}
            for name in order:
                run = SimpleNamespace(binary=getattr(args, name), certs=args.certs,
                                      output=args.output, deadline=30)
                cache = work / f"run-{index}-{name}"
                row = await harness.run_receive(run, payload, cache, processes[name][1],
                                                "adaptive", f"pair-{index}-{name}")
                harness.clean(cache, work)
                current[name] = row
            a, b = current["baseline"], current["candidate"]
            verified = all(row["status"] == "PASS" and row["artifact"] == fixture["artifact"]
                           for row in (a, b))
            current["paired_rate"] = a["wall_ms"] / b["wall_ms"] if verified else None
            with (args.output / "pairs.jsonl").open("a", encoding="utf-8") as log:
                log.write(json.dumps(current) + "\n")
            if index >= 0:
                results.append(current)
        rates = [row["paired_rate"] for row in results if row["paired_rate"] is not None]
        median = statistics.median(rates) if rates else None
        report = {"status": "PASS" if len(rates) == 20 and median >= .95 else "FAIL",
                  "median_ratio": median, "pairs": len(rates), "fixture": fixture,
                  "baseline_binary_sha256": hashlib.file_digest(args.baseline.open("rb"), "sha256").hexdigest(),
                  "candidate_binary_sha256": hashlib.file_digest(args.candidate.open("rb"), "sha256").hexdigest(),
                  "working_volume_path": str(work)}
        (args.output / "summary.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(report))
    finally:
        for process, _, collector in processes.values():
            process.stdin.close()
            try:
                await asyncio.wait_for(process.wait(), 6)
            except asyncio.TimeoutError:
                process.kill()
                await process.wait()
            if collector:
                await collector


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("baseline", "candidate", "certs", "scratch", "output"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    root = args.scratch.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="kvalah-traffic-pairs-", dir=root) as path:
        work = Path(path).resolve(strict=True)
        assert work.parent == root and work.name.startswith("kvalah-traffic-pairs-")
        asyncio.run(pairs(args, work))
