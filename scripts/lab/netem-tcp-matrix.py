"""Use Linux netem in throwaway namespaces for stock TCP or the signed Kvalah fixture."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import threading
import time

BYTES = 32 * 1024**2
CHUNK = bytes(range(256)) * 256
PORT = "127.0.0.1"
PROBES = 8
SEED = 20261204


def scenarios():
    cases = [
        (f"loss-{p}", ["delay", "10ms", "loss", f"{p}%"], 180) for p in (0, 1, 5, 10, 20)
    ] + [
        (f"latency-{d}", ["delay", f"{d}ms"], 150) for d in (1, 10, 50, 100, 250, 500, 1000)
    ] + [
        (f"bandwidth-{b}", ["delay", "1ms", "rate", f"{b}mbit"], max(90, 360 // b))
        for b in (1, 5, 10, 50, 100, 1000)
    ]
    cases.append(("jitter-duplicate-reorder",
                  ["delay", "60ms", "20ms", "25%", "loss", "5%", "duplicate", "2%", "reorder", "10%", "30%"],
                  180))
    return cases


def tcp():
    checks = {}
    payload_sha = hashlib.sha256()
    for _ in range(BYTES // len(CHUNK)):
        payload_sha.update(CHUNK)

    def server(listener):
        try:
            with listener.accept()[0] as peer:
                peer.settimeout(45)
                peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                for _ in range(PROBES):
                    control = peer.recv(1)
                    if not control:
                        raise EOFError("missing echo")
                    peer.sendall(control)
                digest = hashlib.sha256()
                count = 0
                while count < BYTES:
                    if not (part := peer.recv(min(256 * 1024, BYTES - count))):
                        raise EOFError("short payload")
                    digest.update(part)
                    count += len(part)
                checks.update(bytes=count, sha256=digest.hexdigest())
                peer.sendall(digest.digest())
        except (OSError, EOFError) as error:
            checks["error"] = str(error)

    def make_listener():
        listener = socket.socket()
        listener.settimeout(45)
        listener.bind((PORT, 0))
        listener.listen(1)
        return listener

    timings = []
    with make_listener() as listener:
        thread = threading.Thread(target=server, args=(listener,), daemon=True)
        thread.start()
        try:
            with socket.create_connection(listener.getsockname(), timeout=45) as peer:
                peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                for _ in range(PROBES):
                    start = time.monotonic()
                    peer.sendall(b"x")
                    assert peer.recv(1) == b"x"
                    timings.append((time.monotonic() - start) * 1000)
                start = time.monotonic()
                for _ in range(BYTES // len(CHUNK)):
                    peer.sendall(CHUNK)
                ack = bytearray()
                while len(ack) < 32 and (data := peer.recv(32 - len(ack))):
                    ack.extend(data)
                seconds = time.monotonic() - start
                assert ack == payload_sha.digest()
                checks["wall_seconds"] = seconds
                checks["mbps_with_ack"] = BYTES * 8 / 1_000_000 / seconds
        except (OSError, AssertionError) as error:
            checks["client_error"] = str(error) or type(error).__name__
        thread.join(timeout=1)
    checks["echo_ms"] = timings
    checks["status"] = ("PASS" if checks.get("sha256") == payload_sha.hexdigest()
                        and "wall_seconds" in checks else "FAIL")
    return checks


def isolated(outer, settings, fixture):
    assert os.readlink("/proc/self/ns/net") != outer, "refusing non-isolated qdisc"
    assert [name for _, name in socket.if_nameindex()] == ["lo"]
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    action = ["tc", "qdisc", "add", "dev", "lo", "root", "netem", "limit", "2000",
              *settings, "seed", str(SEED)]
    subprocess.run(action, check=True)
    if fixture:
        subprocess.run(fixture["command"], stdout=subprocess.DEVNULL, check=True)
        data = json.loads((Path(fixture["output"]) / "result.json").read_text(encoding="utf-8"))
        if "control" in data:
            result = {"status": data["control"]["status"], "control": data["control"]}
        else:
            observations = data["observations"]
            result = {"status": "PASS" if observations["adaptive"]["status"] == "PASS" else "FAIL",
                      "comparison": observations}
    else:
        result = tcp()
    result["qdisc"] = subprocess.check_output(["tc", "-s", "qdisc", "show", "dev", "lo"], text=True)
    if fixture:
        with (Path(fixture["output"]) / "qdisc.json").open("x", encoding="utf-8") as file:
            json.dump({"qdisc": result["qdisc"], "configured": settings}, file, indent=2)
    print(json.dumps(result))


def run(case, fixture):
    name, params, deadline = case
    outer = os.readlink("/proc/self/ns/net")
    if fixture:
        work = fixture.workspace / name
        output = fixture.evidence / name
        child = {"output": str(output), "command": [
            sys.executable, str(Path(__file__).with_name("net-resilience.py")),
            str(fixture.binary), str(fixture.certs), str(work), str(output),
            "--suite", "control" if fixture.control_only else "profile",
            "--deadline", str(deadline + 30), "--chunk-kib", str(fixture.chunk_kib),
        ]}
        deadline = 2 * deadline + 90
    else:
        child = None
    command = ["unshare", "--user", "--map-root-user", "--net", sys.executable,
               str(Path(__file__).resolve()), "--inner", outer, json.dumps(params), json.dumps(child)]
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as child:
        try:
            output, error = child.communicate(timeout=deadline)
            if child.returncode == 0:
                result = json.loads(output)
            else:
                result = {"status": "FAIL" if "TimeoutError" in error else "BLOCKED",
                          "reason": error.strip(), "exit": child.returncode}
        except subprocess.TimeoutExpired:
            # This group was created for this one isolated scenario.
            os.killpg(child.pid, signal.SIGKILL)
            child.communicate()
            result = {"status": "FAIL", "reason": "scenario_deadline", "deadline_s": deadline}
    result.update(case=name, configured=params, volume_bytes=BYTES)
    print(name, result["status"], flush=True)
    return result


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--inner":
        isolated(sys.argv[2], json.loads(sys.argv[3]), json.loads(sys.argv[4]))
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("output", type=Path)
        parser.add_argument("--jobs", type=int, choices=range(1, 9), default=6)
        parser.add_argument("--case", action="append", choices=[s[0] for s in scenarios()])
        parser.add_argument("--binary", type=Path)
        parser.add_argument("--certs", type=Path)
        parser.add_argument("--workspace", type=Path)
        parser.add_argument("--evidence", type=Path)
        parser.add_argument("--chunk-kib", type=int, choices=(256, 512, 1024, 2048, 4096), default=4096)
        parser.add_argument("--control-only", action="store_true")
        args = parser.parse_args()
        fixture = None
        if any([args.binary, args.certs, args.workspace, args.evidence]):
            if not all([args.binary, args.certs, args.workspace, args.evidence]):
                parser.error("binary, certs, workspace and evidence are required together")
            args.workspace.mkdir()
            args.evidence.mkdir()
            fixture = args
        selected = [case for case in scenarios() if not args.case or case[0] in args.case]
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            observations = list(pool.map(lambda case: run(case, fixture), selected))
        with args.output.open("x", encoding="utf-8") as file:
            scope = ("signed Kvalah HTTPS control only" if fixture and fixture.control_only else
                     "signed Kvalah HTTPS" if fixture else "raw TCP")
            json.dump({"scope": f"Linux netem {scope}, 32 MiB, isolated namespaces",
                       "seed": SEED, "cases": observations}, file, indent=2)
            file.write("\n")
