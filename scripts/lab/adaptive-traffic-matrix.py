"""Run the preregistered bandwidth and latency cases in private Linux namespaces."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time


def inside(parent, settings, work, evidence, args):
    assert os.readlink("/proc/self/ns/net") != parent
    assert [name for _, name in socket.if_nameindex()] == ["lo"]
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    subprocess.run(["tc", "qdisc", "add", "dev", "lo", "root", "netem", "limit", "2000",
                    *settings, "seed", "20261204"], check=True)
    command = [sys.executable, str(Path(__file__).with_name("net-resilience.py")),
               str(args.binary), str(args.certs), work, evidence,
               "--suite", "control" if args.mode == "idle" else "paced",
               "--chunk-kib", str(args.chunk_kib),
               "--transfer-limit", str(args.deadline), "--deadline", str(args.deadline + 20)]
    if args.mode in ("fixed", "adaptive"):
        command.extend(["--pacing", args.mode, "--bits", str(args.bps)])
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                          env={**os.environ, "KVALAH_LAB_PROFILE_PHASES": "1"}) as harness:
        # The harness creates its own output directory. The separate file
        # keeps transport evidence even during a cancellation or deadline.
        sample = Path(evidence).with_name(Path(evidence).name + "-tcp.log")
        with sample.open("x") as sockets:
            while harness.poll() is None:
                sockets.write(f"{time.time_ns() // 1_000_000}\n")
                sockets.flush()
                subprocess.run(["ss", "-ntim"], stdout=sockets, check=True)
                time.sleep(2)
        _stdout, error = harness.communicate()
    qdisc = subprocess.check_output(["tc", "-s", "qdisc", "show", "dev", "lo"], text=True)
    if harness.returncode == 0:
        contents = json.loads((Path(evidence) / "result.json").read_text(encoding="utf-8"))
        row = contents.get("control") or contents["observations"]["adaptive"]
    else:
        row = {"status": "INCOMPLETE", "stderr": error, "exit": harness.returncode}
    print(json.dumps({**row, "qdisc": qdisc}))


def measure(args, item):
    name, settings, mode, bps, chunk, deadline = item
    outer = os.readlink("/proc/self/ns/net")
    command = ["unshare", "--user", "--map-root-user", "--net", sys.executable, __file__,
               str(args.binary), str(args.certs), str(args.workspace), str(args.evidence),
               "--inner", outer, json.dumps(settings), name, mode, str(bps), str(chunk), str(deadline)]
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as process:
        try:
            out, err = process.communicate(timeout=deadline + 55)
            row = json.loads(out) if process.returncode == 0 else {
                "status": "BLOCKED", "stderr": err, "exit": process.returncode,
            }
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            row = {"status": "INCOMPLETE", "reason": "namespace_deadline"}
    row.update(name=name, settings=settings, mode=mode, bps=bps, chunk_kib=chunk,
               deadline_s=deadline)
    (args.evidence / f"{name}.json").write_text(json.dumps(row, indent=2) + "\n", encoding="utf-8")
    print(name, row["status"], flush=True)
    return row


def cases():
    for speed in (1, 5, 10, 50):
        for mode in ("idle", "unpaced", "fixed", "adaptive"):
            yield (f"rate-{speed}-{mode}", ["delay", "1ms", "rate", f"{speed}mbit"],
                   mode, speed * 1_000_000, 4096,
                   25 if mode == "idle" else max(120, 480 // speed))
    for rtt in (250, 500, 1000):
        for chunk in (4096, 1024):
            yield (f"rtt-{rtt}-{chunk}", ["delay", f"{rtt // 2}ms"],
                   "unpaced", 0, chunk, 180)


def closure_cases():
    # 1000 ms one-way reproduces the older matrix's latency-1000 label.
    for rtt, chunk in ((500, 1024), (1000, 512), (2000, 512), (2000, 4096)):
        yield (f"rtt-{rtt}-{chunk}", ["delay", f"{rtt // 2}ms"],
               "unpaced", 0, chunk, 180)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("binary", "certs", "workspace", "evidence"):
        parser.add_argument(field, type=Path)
    parser.add_argument("--jobs", type=int, choices=range(1, 9), default=6)
    parser.add_argument("--group", choices=("rate", "rtt", "closure", "all"), default="all")
    parser.add_argument("--inner", nargs=7)
    args = parser.parse_args()
    if args.inner:
        parent, settings, name, args.mode, bps, chunk, deadline = args.inner
        args.bps, args.chunk_kib, args.deadline = map(int, (bps, chunk, deadline))
        inside(parent, json.loads(settings), str(args.workspace / name),
               str(args.evidence / name), args)
    else:
        args.workspace.mkdir()
        args.evidence.mkdir()
        selected = list(closure_cases()) if args.group == "closure" else [
            item for item in cases() if args.group in ("all", item[0].split("-")[0])]
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            rows = list(pool.map(lambda item: measure(args, item), selected))
        source = {row["name"]: row for row in rows}
        for row in rows:
            if row["mode"] == "idle" or not row["bps"]:
                continue
            base = source[row["name"].rsplit("-", 1)[0] + "-idle"].get("control", {})
            control = row.get("control", {})
            p95 = control.get("p95_ms")
            row["additional_control_p95_ms"] = (
                p95 - base["p95_ms"] if p95 is not None and base.get("p95_ms") is not None else None
            )
            row["control_gate"] = (
                "PASS" if row["status"] == "PASS" and control.get("errors") == base.get("errors") == 0
                and row["additional_control_p95_ms"] is not None
                and row["additional_control_p95_ms"] <= 250 else "FAIL"
            )
        (args.evidence / "matrix.json").write_text(json.dumps(rows, indent=2) + "\n", encoding="utf-8")
