"""Measure control while a signed transfer crosses changing link capacities."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import threading
import time

# The stages use one finite offer window. Completion and active transfer are
# recorded separately, so idle samples cannot qualify a loaded stage.
STAGES = ((100, 50), (10, 24), (1, 26), (50, 36))


def percentile(samples, q):
    if not samples:
        return None
    samples.sort()
    return samples[(len(samples) * q + 99) // 100 - 1]


def ticks():
    return time.time_ns() // 1_000_000


def tc(action, rate):
    subprocess.run(["tc", "qdisc", action, "dev", "lo", "root", "netem",
                    "limit", "2000", "delay", "1ms", "rate", f"{rate}mbit"], check=True)


def event_lines(log):
    return [json.loads(line) for line in log.read_text().splitlines()
            if line.startswith("{")]


def resource_sample(pid, cache):
    process = Path("/proc") / str(pid)
    try:
        fields = (process / "stat").read_text().rsplit(")", 1)[1].split()
        cpu_seconds = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
        status = (process / "status").read_text().splitlines()
        rss = next(int(line.split()[1]) * 1024 for line in status if line.startswith("VmRSS:"))
        descriptors = len(list((process / "fd").iterdir()))
    except (FileNotFoundError, StopIteration, ProcessLookupError):
        return None
    artifacts = {}
    for path in cache.iterdir():
        try:
            metadata = path.stat()
            if path.is_file():
                artifacts[(metadata.st_dev, metadata.st_ino)] = metadata.st_size
        except FileNotFoundError:
            continue
    return {"pid": pid, "rss_bytes": rss, "fds": descriptors, "cpu_seconds": cpu_seconds,
            "staging_bytes": sum(artifacts.values())}


def inner(args, mode, parent):
    if os.readlink("/proc/self/ns/net") == parent or [n for _, n in socket.if_nameindex()] != ["lo"]:
        raise ValueError("expected a private network namespace with only loopback")
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    work, raw = args.workspace / mode, args.output / mode
    work.mkdir()
    raw.mkdir()
    subprocess.run([args.binary, "prepare", work, "512", "4096"],
                   check=True, stdout=(raw / "fixture.json").open("x"))
    tc("add", STAGES[0][0])
    env = {**os.environ, "KVALAH_LAB_PROFILE_PHASES": "1"}
    config = [mode, "100000000"] if mode != "idle" else []
    with subprocess.Popen([args.binary, "serve", work, args.certs, "0", *config],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True, env=env) as server:
        first = server.stdout.readline()
        origin = json.loads(first)["origin"]

        def drain():
            with (raw / "server.jsonl").open("x") as log:
                log.write(first)
                for line in server.stdout:
                    log.write(line)

        output = threading.Thread(target=drain)
        output.start()
        cache = work / "cache"
        cache.mkdir()
        stages = []
        duration = sum(seconds for _, seconds in STAGES)
        try:
            with (raw / "receiver.jsonl").open("x") as log, subprocess.Popen(
                [args.binary, "receive", work, args.certs, cache, origin,
                 "control" if mode == "idle" else "adaptive", str(duration * 1000 + 3000)],
                stdout=log, stderr=log, env=env
            ) as receiver, (raw / "sockets.log").open("x") as sockets, (raw / "resources.jsonl").open("x") as resources:
                for i, (speed, span) in enumerate(STAGES):
                    if i:
                        tc("change", speed)
                    stage = {"start_ms": ticks(), "rate_mbps": speed}
                    until = time.monotonic() + span
                    while (left := until - time.monotonic()) > 0:
                        sockets.write(f"{ticks()} {speed} Mbps\n")
                        subprocess.run(["ss", "-ntim"], stdout=sockets, check=True)
                        subprocess.run(["tc", "-s", "qdisc", "show", "dev", "lo"],
                                       stdout=sockets, check=True)
                        sample = {"time_ms": ticks(), "rate_mbps": speed,
                                  "worker": resource_sample(receiver.pid, cache),
                                  "server": resource_sample(server.pid, work)}
                        resources.write(json.dumps(sample) + "\n")
                        time.sleep(min(left, 2))
                    stage["end_ms"] = ticks()
                    stages.append(stage)
                receiver.wait(timeout=10)
        finally:
            server.stdin.close()
            server.wait(timeout=8)
            output.join()
    records = event_lines(raw / "receiver.jsonl")
    samples = [x for x in records if "control_at_ms" in x]
    controller = [x for x in event_lines(raw / "server.jsonl") if "rate_bytes_s" in x]
    for phase in stages:
        lo, hi = phase["start_ms"], phase["end_ms"]
        available = [x for x in samples if lo <= x["control_at_ms"] <= hi]
        used = available if mode == "idle" else [x for x in available if x["data_active"]]
        phase.update(samples=len(used), errors=sum(not x["ok"] for x in used),
                     p95_ms=percentile([x["rtt_ms"] for x in used if x["ok"]], 95))
        rates = [x["rate_bytes_s"] for x in controller if lo <= x["at_ms"] <= hi]
        if rates:
            phase["rates_bytes_s"] = [min(rates), rates[-1], max(rates)]
    whole = [x["rtt_ms"] for x in samples if x["ok"] and (mode == "idle" or x["data_active"])]
    return {"mode": mode, "full_p95_ms": percentile(whole, 95), "stages": stages,
            "last": records[-1]}


def run_isolated(args, mode):
    outer = os.readlink("/proc/self/ns/net")
    invocation = ["unshare", "--user", "--map-root-user", "--net", sys.executable,
                  __file__, str(args.binary), str(args.certs), str(args.workspace),
                  str(args.output), "--inner", mode, outer]
    with subprocess.Popen(invocation, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as process:
        try:
            out, error = process.communicate(timeout=190)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            return {"mode": mode, "status": "FAIL", "reason": "scenario deadline"}
        if process.returncode:
            return {"mode": mode, "status": "BLOCKED", "reason": error}
        return json.loads(out)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "certs", "workspace", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--inner", nargs=2)
    args = parser.parse_args()
    if args.inner:
        print(json.dumps(inner(args, *args.inner)))
    else:
        args.workspace.mkdir()
        args.output.mkdir()
        with ThreadPoolExecutor(max_workers=3) as pool:
            idle, fixed, auto = pool.map(lambda mode: run_isolated(args, mode), ("idle", "fixed", "auto"))
        for trial in (fixed, auto):
            if trial.get("stages") and idle.get("stages"):
                phase_ok = []
                for left, right in zip(idle["stages"], trial["stages"], strict=True):
                    a, b = left["p95_ms"], right["p95_ms"]
                    delta = b - a if a is not None and b is not None else None
                    right["additional_p95_ms"] = delta
                    phase_ok.append(delta is not None and delta <= 250 and left["errors"] == right["errors"] == 0
                                    and left["samples"] >= 20 and right["samples"] >= 20)
                a, b = idle["full_p95_ms"], trial["full_p95_ms"]
                delta = b - a if a is not None and b is not None else None
                trial["additional_full_p95_ms"] = delta
                trial["status"] = ("PASS" if all(phase_ok) and delta is not None and delta <= 250
                                   else "FAIL")
        report = {"status": auto.get("status", "BLOCKED"), "modes": [idle, fixed, auto]}
        (args.output / "results.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps({"status": report["status"], "auto": auto.get("stages")}))
