"""Replay selected proofs by reading existing archives without unpacking them into Git."""

import argparse
import base64
import hashlib
import json
import subprocess
import tempfile
from pathlib import Path
from zipfile import ZipFile


CHECKPOINTS = (
    (
        "language-expert-v2", "CROSS-EVAL-01",
        "checkpoints/language-expert-v2.safetensors",
        "fca8e8a495d7f20bf5eb9e390b4168beb4e1ca25cc683bded51a8378334359f4",
    ),
    (
        "mlx-stability-01-v6", "MLX-STABILITY-01",
        "checkpoints/v06-577939527473.safetensors",
        "577939527473dcb03e19ddfe612b77363e436aa6f853850ed2a898aa0e67d4ba",
    ),
)
FROZEN_A = "404c5005ca80d3a0be40d484ac5797ebbab5823adbf42a3e5332554548bfe04b"
NODE_RUNNER = Path(__file__).with_name("history-node.mjs")


def run(*command):
    result = subprocess.run(command, capture_output=True, check=False, timeout=90)
    if result.returncode:
        raise RuntimeError(f"historical verifier failed for {command[0]} ({result.returncode})")
    return json.loads(result.stdout)


def json_member(archive, name):
    return json.loads(archive.read(name))


def verify_archives(root):
    inventory = json.loads((root / "docs/rust-migration/module-inventory.json").read_text(
        encoding="utf-8-sig"))
    archive_paths = {}
    outcomes = []
    for row in inventory["golden_fixtures"]:
        path = root / row["archive"]
        suite = row["suite"]
        if not path.is_file():
            outcomes.append({"id": suite, "source": row["archive"], "status": "BLOCKED",
                             "expected_sha256": row["sha256"], "reason": "archive unavailable"})
            continue
        with path.open("rb") as stream:
            sha = hashlib.file_digest(stream, "sha256").hexdigest()
        size = path.stat().st_size
        row_passed = sha == row["sha256"] and size == row["bytes"]
        manifest_records = []
        if row_passed:
            with ZipFile(path) as archive:
                for manifest in row["manifest_entries"]:
                    actual = hashlib.sha256(archive.read(manifest["entry"])).hexdigest()
                    manifest_records.append({"member": manifest["entry"], "sha256": actual,
                                             "matches": actual == manifest["sha256"]})
            row_passed = all(entry["matches"] for entry in manifest_records)
        outcomes.append({
            "id": suite, "source": row["archive"], "bytes": size, "sha256": sha,
            "expected_sha256": row["sha256"], "manifests": manifest_records,
            "status": "PASS" if row_passed else "FAIL",
        })
        if row_passed:
            archive_paths[suite] = path
    return archive_paths, outcomes


def checkpoint_cases(archive_paths, oracle, candidate, folder):
    checks = []
    for name, suite, member, expected in CHECKPOINTS:
        context = {"id": name, "archive": suite, "member": member,
                   "expected_sha256": expected, "expected_frozen_a": FROZEN_A}
        if suite not in archive_paths:
            checks.append({**context, "status": "BLOCKED", "reason": "verified archive unavailable"})
            continue
        with ZipFile(archive_paths[suite]) as archive:
            if archive.getinfo(member).file_size > 32 << 20:
                raise ValueError("historical checkpoint exceeds fixture size limit")
            payload = archive.read(member)
        copied = folder / f"{name}.safetensors"
        copied.write_bytes(payload)
        node = run("node", NODE_RUNNER, oracle, "checkpoint", copied)
        rust = run(candidate, "inspect-checkpoint", copied)
        writer = run(candidate, "reencode-checkpoint", copied)
        actual = hashlib.sha256(payload).hexdigest()
        ok = (actual == expected == node["sha256"] == node["reencoded_sha256"]
              == rust["sha256"] == writer["sha256"]
              and FROZEN_A == node["frozen"] == rust["frozen"]
              and node["same_bytes"] and writer["same_bytes"]
              and len(payload) == node["bytes"] == writer["bytes"])
        checks.append({**context, "status": "PASS" if ok else "FAIL", "archive_member_sha256": actual,
                       "node": node, "rust_reader": rust, "rust_writer": writer})
    return checks


def signature_cases(archive_paths, oracle, candidate, folder):
    cases = []
    unavailable = []

    def add(identifier, key, envelope, field, source):
        payload = json.dumps(envelope[field], ensure_ascii=True, separators=(",", ":")).encode()
        cases.append({"id": identifier, "op": "ed25519", "canonical": True, "key": key,
                      "data_b64": base64.b64encode(payload).decode(),
                      "signature": envelope["signature"], "source": source})

    if "EVAL-04" in archive_paths:
        with ZipFile(archive_paths["EVAL-04"]) as archive:
            key_proof = json_member(archive, "signature-verification.json")
            coordinator_key = key_proof["coordinator_public_key_spki_base64"]
            worker_key = key_proof["mac_worker_public_key_spki_base64"]
            add("eval04-assignment", coordinator_key,
                json_member(archive, "assignment.envelope.json"), "manifest", "assignment.envelope.json")
            add("eval04-worker-receipt", worker_key,
                json_member(archive, "worker-receipt.json"), "record", "worker-receipt.json")
            add("eval04-calibration", worker_key, json_member(archive, "calibration.json"),
                "record", "calibration.json")
    else:
        unavailable.append("EVAL-04")
    if "DEV8-HOTFIX-01" in archive_paths:
        with ZipFile(archive_paths["DEV8-HOTFIX-01"]) as archive:
            proofs = json_member(archive, "calibration-verification.json")["rog"]["signed_proofs"]
            for proof in proofs:
                label = f"dev8-hotfix-rog-{proof['mode']}"
                add(f"{label}-assignment", proof["coordinator_public_key"], proof["assignment"],
                    "manifest", "calibration-verification.json")
                add(f"{label}-calibration", proof["worker_public_key"], proof["calibration"],
                    "record", "calibration-verification.json")
    else:
        unavailable.append("DEV8-HOTFIX-01")
    local = folder / "private-proof-inputs.json"
    local.write_text(json.dumps(cases, ensure_ascii=True), encoding="ascii")
    node = {row["id"]: row["outcome"] for row in run("node", NODE_RUNNER, oracle, "verify", local)}
    rust = {row["id"]: row["outcome"] for row in run(candidate, "candidate", local)}
    observations = []
    for case in cases:
        name = case["id"]
        accepted = {"ok": True, "value": True}
        observations.append({"id": name, "expected": "VALID", "node": node.get(name),
                             "member": case["source"],
                             "payload_fixture_sha256": hashlib.sha256(base64.b64decode(case["data_b64"])).hexdigest(),
                             "rust": rust.get(name),
                             "status": "PASS" if node.get(name) == rust.get(name) == accepted else "FAIL"})
    return observations + [{"id": suite, "status": "BLOCKED", "reason": "verified archive unavailable"}
                           for suite in unavailable]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive_root", type=Path)
    parser.add_argument("oracle", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    archives, integrity = verify_archives(args.archive_root.resolve())
    with tempfile.TemporaryDirectory(prefix="kvalah-rust01-") as temporary:
        folder = Path(temporary)
        checkpoints = checkpoint_cases(archives, args.oracle.resolve(), args.candidate.resolve(), folder)
        signatures = signature_cases(archives, args.oracle.resolve(), args.candidate.resolve(), folder)
    _, after = verify_archives(args.archive_root.resolve())
    statuses = {row["status"] for row in integrity + checkpoints + signatures}
    if integrity != after:
        statuses.add("FAIL")
    status = "FAIL" if "FAIL" in statuses else "BLOCKED" if "BLOCKED" in statuses else "PASS"
    output = {"status": status, "archives": integrity, "archives_identical_after_replay": integrity == after,
              "checkpoints": checkpoints,
              "signed_envelopes": signatures}
    args.output.write_text(json.dumps(output, indent=2) + "\n", encoding="utf-8")
    print(f"{status}: {len(integrity)} archives, {len(checkpoints)} checkpoints, {len(signatures)} proofs")
    return status != "PASS"


if __name__ == "__main__":
    raise SystemExit(main())
