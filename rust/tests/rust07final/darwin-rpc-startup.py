"""Measure startup of the pinned upstream ARM64 RPC binary outside Desktop."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import socket
import subprocess
import time


def capture(command):
    try:
        result = subprocess.run(command, capture_output=True, text=True, errors="replace", timeout=12)
        return {"returncode": result.returncode, "stdout": result.stdout[-24_000:],
                "stderr": result.stderr[-24_000:]}
    except subprocess.TimeoutExpired:
        return {"status": "TIMEOUT"}


def probe(binary, mode, out):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as guard:
        guard.bind(("127.0.0.1", 0))
        port = guard.getsockname()[1]
    args = ["--host", "127.0.0.1", "--port", str(port), "--threads", "1"]
    if mode != "default":
        args.extend(["--device", "CPU"])
    env = os.environ.copy()
    if mode == "cpu-without-metal":
        env["GGML_METAL_DEVICES"] = "0"
    else:
        env.pop("GGML_METAL_DEVICES", None)
    log = out / f"official-rpc-{mode}.log"
    began = time.monotonic()
    ready = None
    with log.open("wb") as stream:
        child = subprocess.Popen([str(binary), *args], cwd=binary.parent, env=env,
                                 stdin=subprocess.DEVNULL, stdout=stream, stderr=subprocess.STDOUT)
        try:
            while child.poll() is None and time.monotonic() - began < 12:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.15):
                        ready = round((time.monotonic() - began) * 1000, 2)
                    break
                except OSError:
                    time.sleep(0.05)
            pre_stop = child.poll()
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
    metal_initialized = "ggml_metal_" in log.read_text(encoding="utf-8", errors="replace")
    passed = ready is not None and not (mode == "cpu-without-metal" and metal_initialized)
    return {"status": "PASS" if passed else "FAIL", "tcp_ready_ms": ready,
            "exit_before_stop": pre_stop, "args": args, "output": log.name,
            "metal_device_count_env": env.get("GGML_METAL_DEVICES"), "metal_initialized": metal_initialized}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rpc", type=Path)
    parser.add_argument("server", type=Path)
    parser.add_argument("output", type=Path)
    options = parser.parse_args()
    rpc = options.rpc.resolve(strict=True)
    server = options.server.resolve(strict=True)
    out = options.output
    out.mkdir(parents=True, exist_ok=True)
    data = {"platform": platform.platform(), "backend": "official upstream macOS ARM64",
            "display": capture(["/usr/sbin/system_profiler", "SPDisplaysDataType", "-json"]),
            "rpc": {"sha256": hashlib.sha256(rpc.read_bytes()).hexdigest(),
                    "loader": capture(["/usr/bin/otool", "-L", str(rpc)]),
                    "mach_o": capture(["/usr/bin/lipo", "-archs", str(rpc)]),
                    "help": capture([str(rpc), "--help"])},
            "server": {"sha256": hashlib.sha256(server.read_bytes()).hexdigest(),
                       "devices": capture([str(server), "--list-devices"])},
            "startup": {mode: probe(rpc, mode, out) for mode in ("default", "explicit-cpu", "cpu-without-metal")}}
    (out / "official-rpc-startup.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    for mode, stat in data["startup"].items():
        print(f"{mode}: {stat['status']}, readiness={stat['tcp_ready_ms']}, exit={stat['exit_before_stop']}")
    if data["startup"]["cpu-without-metal"]["status"] != "PASS":
        raise SystemExit("The official ARM64 binary did not reach CPU readiness with zero Metal devices")


if __name__ == "__main__":
    main()
