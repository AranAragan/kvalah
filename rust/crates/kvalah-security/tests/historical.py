"""Verify historical signatures locally, returning only evidence IDs and digests."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
from zipfile import ZipFile


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def member(archive, name):
    return json.loads(archive.read(name))


def inputs(archive_id, archive):
    if archive_id == "EVAL-04":
        keys = member(archive, "signature-verification.json")
        for kind, filename, owner in [
            ("assignment", "assignment.envelope.json", "coordinator"),
            ("worker-receipt", "worker-receipt.json", "mac_worker"),
            ("calibration", "calibration.json", "mac_worker"),
        ]:
            yield f"eval04-{kind}", keys[f"{owner}_public_key_spki_base64"], member(archive, filename)
    else:
        proofs = member(archive, "calibration-verification.json")["rog"]["signed_proofs"]
        for proof in proofs:
            for kind, owner in [("assignment", "coordinator"), ("calibration", "worker")]:
                yield f"dev8-hotfix-rog-{proof['mode']}-{kind}", proof[f"{owner}_public_key"], proof[kind]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workspace", type=Path)
    parser.add_argument("rust_probe", type=Path)
    parser.add_argument("rust01_history", type=Path)
    args = parser.parse_args()
    baseline = json.loads(args.rust01_history.read_text(encoding="utf-8-sig"))
    required = {p["id"] for p in baseline["signed_envelopes"]}
    result = []
    for item in baseline["archives"]:
        if item["id"] not in {"EVAL-04", "DEV8-HOTFIX-01"}:
            continue
        path = args.workspace / item["source"]
        before = digest(path)
        if before != item["expected_sha256"]:
            raise ValueError(f"historical archive digest mismatch for {item['id']}")
        with ZipFile(path) as archive:
            for name, key, envelope in inputs(item["id"], archive):
                body = json.dumps({"verify": {"key": key, "envelope": envelope}}).encode()
                response = subprocess.run([str(args.rust_probe.resolve())], input=body,
                                          stdout=subprocess.PIPE, check=True, timeout=30)
                observation = json.loads(response.stdout)
                result.append({"id": name, "archive_sha256": before, **observation})
        if before != digest(path):
            raise ValueError("historical archive changed")
    ok = {r["id"] for r in result} == required and len(result) == len(required) == 9 and all(r["ok"] for r in result)
    print(json.dumps({"status": "PASS" if ok else "FAIL", "signatures": result, "archive_hashes_preserved": True}, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
