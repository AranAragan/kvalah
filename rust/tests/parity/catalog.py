"""Produce migration and fixture catalogs from the audited sources and recorded evidence."""

import argparse
import ast
import hashlib
import json
import re
from collections import defaultdict
from pathlib import Path


TARGETS = {
    "app-storage": ("RUST-03", "kvalah-storage"),
    "compute-control": ("RUST-04", "kvalah-coordinator"),
    "compute-protocol": ("RUST-06", "kvalah-fusion"),
    "coordinator": ("RUST-04", "kvalah-coordinator"),
    "expert-fusion": ("RUST-06", "kvalah-fusion"),
    "governor": ("RUST-04", "kvalah-governor"),
    "worker": ("RUST-05", "kvalah-worker"),
    "runtime-setup": ("RUST-02", "kvalah-python-supervisor"),
    "agent-app": ("RUST-07", "kvalah-agent"),
    "inference-and-hybrid": ("RUST-07", "kvalah-inference"),
    "offload-deterministic": ("RUST-08", "kvalah-offload-engine"),
    "offload-engine": ("RUST-08", "kvalah-offload-engine"),
    "offload-mcp": ("RUST-08", "kvalah-offload"),
    "ci": ("RUST-09", "ci"),
    "distribution": ("RUST-09", "distribution"),
}
PARTIAL = {
    "compute/protocol/hash.mjs": ("kvalah-protocol", "canonical, hash", ("canonical.", "sha."), True),
    "compute/protocol/sign.mjs": ("kvalah-protocol", "signing", ("signature.", "kc2.", "uri."), False),
    "compute/protocol/errors.mjs": ("kvalah-core", "error", ("errors.",), True),
    "compute/protocol/safetensors.mjs": ("kvalah-protocol", "tensors", ("tensor.",), False),
    "compute/protocol/schema.mjs": ("kvalah-protocol", "tensors::verify_file", ("tensor.verify-",), False),
    "compute/fusion/tensor-file.mjs": ("kvalah-protocol", "tensors", ("tensor.write-fusion", "tensor.verify-fusion"), False),
    "compute/fusion/stream.mjs": ("kvalah-protocol", "dto::StreamedArtifact, hash", ("dto.artifact", "sha."), False),
    "compute/fusion/runtime-evidence.mjs": ("kvalah-protocol", "dto::RuntimeEvidence", ("dto.runtime",), False),
    "compute/fusion/renew-diagnostics.mjs": ("kvalah-protocol", "dto::RenewDiagnostics", ("renew.", "dto.renew"), False),
    "compute/fusion/evaluation-protocol.mjs": ("kvalah-protocol", "dto::EvaluationContract", ("dto.evaluation",), False),
    "compute/fusion/queue.mjs": ("kvalah-protocol", "dto::TrainingContract, dto::FusionAssignment", ("dto.contract", "dto.fusion-assignment"), False),
    "compute/coordinator/api.mjs": ("kvalah-protocol", "dto::Health, dto::Heartbeat, signing", ("dto.health", "dto.heartbeat", "kc2."), False),
    "compute/host.mjs": ("kvalah-protocol", "dto::DesktopRpc", ("dto.desktop",), False),
    "compute/worker/sidecar.mjs": ("kvalah-protocol", "dto::SidecarMessage", ("dto.sidecar",), False),
    "offload/compute/ipc-schema.mjs": ("kvalah-protocol", "dto::OffloadMessage", ("dto.offload",), False),
}
ARCHIVE_USAGE = {
    "R60": (None, "historical hybrid CUDA/MLX", "archive identity; reserve for FedAvg replay"),
    "EVAL-04": ("0.10.0-fusion.1.dev.7", "Native MLX, CUDA reference", "assignment, Worker receipt and calibration signatures"),
    "CROSS-EVAL-01": ("0.10.0-fusion.1.dev.7", "CUDA / Native MLX", "Language Expert v2 reader, writer and Frozen A"),
    "MLX-STABILITY-01": ("0.10.0-fusion.1.dev.7", "Native MLX, CUDA validator", "v6 reader, writer and Frozen A"),
    "KVALAH-HETEROGENEOUS-01": ("0.10.0-fusion.1.dev.7", "CUDA / Native MLX", "archive identity; reserve for heterogeneous replay"),
    "DEV8-PREFLIGHT-01": ("0.10.0-fusion.1.dev.8", "Coordinator / CUDA Worker / MLX inventory", "archive identity"),
    "DEV8-HOTFIX-01": ("0.10.0-fusion.1.dev.8-hotfix.1", "Coordinator / CUDA Worker", "bare, candidate and paired assignments and calibrations"),
}


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def json_sha(value):
    encoded = json.dumps(value, ensure_ascii=True, separators=(",", ":"), sort_keys=True)
    return hashlib.sha256(encoded.encode("ascii")).hexdigest()


def source_exports(path):
    source = path.read_text(encoding="utf-8-sig")
    if path.suffix == ".py":
        exported = set()
        for member in ast.parse(source).body:
            if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                if not member.name.startswith("_"):
                    exported.add(member.name)
        return sorted(exported)
    direct = re.findall(r"\bexport\s+(?:async\s+)?(?:class|function|const|let|var)\s+([\w$]+)", source)
    joined = re.findall(r"\bexport\s*\{\s*([^{}]+?)\s*\}", source)
    for group in joined:
        direct.extend(name.strip().split()[-1] for name in group.split(",") if name.strip())
    if re.search(r"\bexport\s+default\b", source):
        direct.append("default")
    if re.search(r"\bmodule\.exports\s*=", source):
        direct.append("module.exports")
    direct.extend(re.findall(r"\b(?:module\.)?exports\.([\w$]+)\s*=", source))
    return sorted(set(direct))


def coverage(oracle, audit, verification, cases, tests_passed):
    inventory = read(audit / "module-inventory.json")
    graph = read(audit / "dependency-graph.json")
    risks = read(audit / "risk-register.json")
    if (inventory["baseline"]["audit"] != verification["commit"]
            or inventory["baseline"]["audit_tree"] != verification["tree"]
            or len(inventory["files"]) != len(verification["files"])):
        raise ValueError("audit inventory does not match verified Oracle")
    source_rows = {item["path"]: item for item in verification["files"]}
    outgoing = defaultdict(set)
    routes = defaultdict(set)
    for edge in graph["edges"]:
        outgoing[edge["from"]].add(edge["to"])
    for route in inventory["http_surfaces"]["routes"]:
        routes[route["source"]].add(f"{route['method']} {route['path']}")
    for wire in inventory["wire_contracts"].values():
        if isinstance(wire, dict) and wire.get("source") and wire.get("messages"):
            routes[wire["source"]].update(wire["messages"])
    rows = []
    for entry in inventory["files"]:
        name = entry["path"]
        source = source_rows[name]
        if source["git_blob"] != entry["oid"]:
            raise ValueError(f"audit blob does not match Oracle: {name}")
        component = entry["component"]
        gate, target = TARGETS.get(component, ("PRESERVE", component))
        path = oracle / name
        exports = source_exports(path) if path.suffix in {".js", ".cjs", ".mjs", ".ts", ".py"} else []
        partial = PARTIAL.get(name)
        status = "NOT_STARTED"
        target_module = path.stem.replace("-", "_") if gate.startswith("RUST-") else None
        proof = []
        parity = "NOT_RUN"
        release_gate = gate
        if partial:
            target, target_module, prefixes, complete = partial
            proof = [case["id"] for case in cases if case["id"].startswith(prefixes)]
            status = "PARITY_VERIFIED" if complete and tests_passed else "IN_PROGRESS"
            parity = "PARITY_VERIFIED" if tests_passed else "BLOCKED"
            release_gate = "RUST-01" if complete else f"RUST-01 slice; {gate}"
        rows.append({
            "source_path": name, "source_commit": verification["commit"],
            "source_sha256": source["sha256"], "git_blob": source["git_blob"],
            "component": component, "target_crate": target if gate != "PRESERVE" or partial else None,
            "target_module": target_module, "public_api": sorted(set(exports) | routes[name]),
            "migration_scope": "preserve" if gate == "PRESERVE" and not partial else "backend",
            "implementation_status": status, "testing_status": parity, "parity_fixtures": proof,
            "open_risks": [risk["id"] for risk in risks["items"] if name in risk["evidence"]],
            "dependencies": sorted(outgoing[name]), "release_gate": release_gate,
        })
    return {
        "source_commit": verification["commit"], "file_count": len(rows),
        "api_extraction": "Explicit JS/TS exports, Python top-level functions/classes, and audited HTTP/IPC routes",
        "preserved_note": "migration_scope=preserve identifies retained files outside backend rewrite",
        "audit_documents": {path.name: sha(path) for path in sorted(audit.iterdir())
                            if path.suffix in {".json", ".md"}},
        "modules": rows,
    }


def fixture_catalog(fixtures, history, cases, golden):
    public = []
    observations = {row["id"]: row["outcome"] for row in golden["observations"]}
    for case in cases:
        public.append({
            "id": case["id"], "source": "rust/tests/fixtures/cases.json",
            "build": golden["oracle_build"], "runtime": f"Node {golden.get('node_version', '24.20.0')}",
            "format": "rust01-case/1", "input_contract": case["op"],
            "sha256": json_sha(case), "expected_result": observations[case["id"]],
            "confidentiality": "public synthetic", "allowed_use": "local and CI parity",
        })
    historical = []
    member_checks = []
    for archive in history["archives"]:
        build, runtime, use = ARCHIVE_USAGE[archive["id"]]
        historical.append({
            "id": archive["id"], "source": archive["source"], "build": build, "runtime": runtime,
            "format": "ZIP", "sha256": archive.get("sha256"), "input_contract": use,
            "expected_result": {"archive_sha256": archive["expected_sha256"],
                                "checkpoints": [row["id"] for row in history["checkpoints"]
                                                if row["archive"] == archive["id"]],
                                "signatures": [row["id"] for row in history["signed_envelopes"]
                                               if row["id"].startswith(
                                                   {"EVAL-04": "eval04-", "DEV8-HOTFIX-01": "dev8-hotfix-"}.get(
                                                       archive["id"], "\0"))]},
            "confidentiality": "local historical", "allowed_use": "local read-only replay",
            "status": archive["status"],
        })
    for row in history["checkpoints"]:
        build, runtime, _ = ARCHIVE_USAGE[row["archive"]]
        member_checks.append({
            "id": row["id"], "source": f"{row['archive']}:{row['member']}", "build": build,
            "runtime": runtime, "format": "FP32 Safetensors",
            "sha256": row.get("archive_member_sha256"), "input_contract": "legacy adapter, frozen A",
            "expected_result": {"sha256": row["expected_sha256"], "frozen_a": row["expected_frozen_a"],
                                "same_bytes": True},
            "confidentiality": "local historical", "allowed_use": "local read-only replay",
            "status": row["status"],
        })
    for row in history["signed_envelopes"]:
        if "member" not in row:
            continue
        suite = "EVAL-04" if row["id"].startswith("eval04-") else "DEV8-HOTFIX-01"
        build, runtime, _ = ARCHIVE_USAGE[suite]
        member_checks.append({
            "id": row["id"], "source": f"{suite}:{row['member']}", "build": build,
            "runtime": runtime, "format": "Ed25519 SPKI + canonical JSON envelope",
            "sha256": row["payload_fixture_sha256"], "input_contract": "payload, signature and public key",
            "expected_result": row["expected"], "confidentiality": "local historical",
            "allowed_use": "local read-only replay", "status": row["status"],
        })
    return {
        "oracle_commit": golden["oracle_commit"], "cases_sha256": sha(fixtures / "cases.json"),
        "golden_sha256": sha(fixtures / "golden.json"),
        "catalog_hash_encoding": "Python JSON sorted keys, compact separators, ASCII escapes",
        "synthetic": public, "historical": historical, "historical_member_checks": member_checks,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oracle", type=Path)
    parser.add_argument("audit", type=Path)
    parser.add_argument("evidence", type=Path)
    args = parser.parse_args()
    work = args.evidence / ".work"
    fixtures = args.oracle / "rust/tests/fixtures"
    cases = read(fixtures / "cases.json")
    golden = read(fixtures / "golden.json")
    verified = read(work / "oracle-verification.json")
    history = read(work / "history-results.json")
    tests_passed = read(work / "windows-release-differential.json")["status"] == "PASS"
    write(args.evidence / "migration-coverage.json",
          coverage(args.oracle, args.audit, verified, cases, tests_passed))
    write(args.evidence / "fixture-manifest.json", fixture_catalog(fixtures, history, cases, golden))


if __name__ == "__main__":
    main()
