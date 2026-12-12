"""Sample RAM and CPU use for one isolated physical QA command and its own children."""
import argparse
import datetime
import json
from pathlib import Path
import platform
import subprocess
import time

import psutil


INTERVAL_S = 0.05


def sample(command):
    start = time.monotonic()
    measurements = {}
    skipped = 0
    with subprocess.Popen(command) as child:
        root = psutil.Process(child.pid)
        while child.poll() is None:
            try:
                group = [root, *root.children(recursive=True)]
            except psutil.NoSuchProcess:
                break
            for process in group:
                try:
                    with process.oneshot():
                        key = process.pid, process.create_time()
                        name = process.name()
                        rss = process.memory_info().rss
                        cpu = process.cpu_times()
                except (psutil.NoSuchProcess, psutil.AccessDenied):
                    skipped += 1
                    continue
                record = measurements.setdefault(key, {
                    "name": name, "samples": 0, "peakRssBytes": 0, "sampledCpuSeconds": 0,
                    "firstSampleMs": round(1000 * (time.monotonic() - start)),
                })
                record["samples"] += 1
                record["peakRssBytes"] = max(record["peakRssBytes"], rss)
                record["sampledCpuSeconds"] = round(cpu.user + cpu.system, 4)
                record["lastSampleMs"] = round(1000 * (time.monotonic() - start))
            time.sleep(INTERVAL_S)
        code = child.wait()
    return {
        "exit": code,
        "platform": platform.system(),
        "arch": platform.machine(),
        "sampleIntervalMs": int(1000 * INTERVAL_S),
        "wallMs": round(1000 * (time.monotonic() - start)),
        "skippedProcessSamples": skipped,
        "measurement": "RSS maximum observed and CPU seconds sampled through the last observation",
        "processes": list(measurements.values()),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    options = parser.parse_args()
    command = options.command[1:] if options.command[:1] == ["--"] else options.command
    if not command:
        parser.error("a QA command is required")
    started = datetime.datetime.now(datetime.timezone.utc)
    result = sample(command)
    result["startedAt"] = started.isoformat()
    options.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    raise SystemExit(result["exit"])


if __name__ == "__main__":
    main()
