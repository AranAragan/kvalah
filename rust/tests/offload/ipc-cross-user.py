"""Two-principal IPC lab. Exchange only a QA endpoint and observations.
Use a dedicated empty exchange directory accessible to both approved sessions.
No credentials or project payloads are written to that directory.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import stat
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parent


def observe(endpoint):
    value = subprocess.check_output([sys.executable, "-I", str(ROOT / "ipc-observe.py"), endpoint], timeout=8)
    obs = json.loads(value)
    if obs["endpoint"] != hashlib.sha256(endpoint.encode()).hexdigest():
        raise ValueError("different endpoint")
    return obs


def write(directory, name, data):
    with (directory / name).open("x", encoding="utf8") as file:
        json.dump(data, file)


def receive(directory, name, end):
    path = directory / name
    while time.monotonic() < end:
        try:
            meta = path.lstat()
            if not stat.S_ISREG(meta.st_mode) or meta.st_size > 4096 or meta.st_nlink != 1:
                raise ValueError("unsafe lab response")
            with path.open("rb") as source:
                if not os.path.samestat(meta, os.fstat(source.fileno())):
                    raise ValueError("changed exchange entry")
                return json.loads(source.read(4097))
        except (FileNotFoundError, json.JSONDecodeError):
            time.sleep(0.15)
    return None


def classify(before, foreign, after):
    if before["code"] != "CONNECTED" or before != after:
        return "FAIL_OWNER"
    if foreign is None:
        return "BLOCKED_NO_PEER"
    if before["principal"] == foreign.get("principal"):
        return "BLOCKED_SAME_PRINCIPAL"
    denial = "ACCESS_DENIED" if os.name == "nt" else "EACCES"
    if foreign.get("endpoint") != before["endpoint"] or foreign.get("code") != denial:
        return "FAIL_ACCESS"
    return "OBSERVED_DENIAL"


def run(args):
    root = args.exchange.resolve(strict=True)
    if not root.is_dir() or args.exchange.is_symlink():
        raise ValueError("need a dedicated exchange directory")
    index = root / "endpoint.json"
    if args.mode == "peer":
        challenge = receive(root, index.name, time.monotonic() + args.seconds)
        if not challenge or not 0 < challenge["expires"] - time.time() <= 300:
            raise ValueError("missing or expired challenge")
        obs = observe(challenge["endpoint"])
        answer = {"nonce": challenge["nonce"], "observation": obs}
        print(json.dumps(answer), flush=True)
        write(root, "peer.json", answer)
        return
    if not args.binary or any(root.iterdir()):
        raise ValueError("owner needs a binary and a new empty exchange directory")
    buf = hashlib.sha256()
    with args.binary.open("rb") as f:
        for part in iter(lambda: f.read(1 << 20), b""):
            buf.update(part)
    child = subprocess.Popen(["node", str(ROOT / "ipc-lab-owner.mjs"), str(args.binary.resolve(strict=True)),
                              str(args.seconds + 5)], stdout=subprocess.PIPE, text=True)
    try:
        address = child.stdout.readline(1024).strip()
        before = observe(address)
        nonce = secrets.token_hex(24)
        write(root, index.name, {"nonce": nonce, "endpoint": address, "expires": time.time()+args.seconds})
        detail = receive(root, "peer.json", time.monotonic()+args.seconds)
        if detail is not None and detail.get("nonce") != nonce:
            raise ValueError("wrong session")
        foreign = None if detail is None else detail["observation"]
        after = observe(address)
        result = {"before": before, "foreign": foreign, "after": after,
                  "binary": buf.hexdigest(), "nonce": nonce, "status": classify(before, foreign, after)}
    finally:
        exit_code = child.wait(timeout=args.seconds + 45)
    result["owner_exit"] = exit_code
    result["retired"] = observe(address)["code"]
    if exit_code or result["retired"] == "CONNECTED":
        result["status"] = "FAIL_RETIREMENT"
    print(json.dumps(result))
    # A matching owner-side observation still requires the independent peer log.
    return 0 if result["status"] == "OBSERVED_DENIAL" else 2


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["owner", "peer"])
    parser.add_argument("exchange", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--seconds", type=int, default=90, choices=range(2, 281), metavar="2..280")
    sys.exit(run(parser.parse_args()))
