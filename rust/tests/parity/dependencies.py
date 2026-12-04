"""Write a lockfile-linked dependency audit and CycloneDX SBOM from Cargo output."""

import argparse
import json
import shutil
import tomllib
from collections import defaultdict
from pathlib import Path

from catalog import read, sha, write


def portable(value, locations):
    if isinstance(value, str):
        for source, label in locations:
            for variant in {str(source), source.as_posix()}:
                value = value.replace(variant, label)
        return value
    if isinstance(value, list):
        return [portable(item, locations) for item in value]
    if isinstance(value, dict):
        return {key: portable(item, locations) for key, item in value.items()}
    return value


def workspace_file_license(pkg, metadata):
    """Recognize Kvalah's inherited root LICENSE, never a dependency's file."""
    if (pkg["source"] is not None or not pkg["name"].startswith("kvalah-")
            or pkg["id"] not in metadata["workspace_members"]
            or not pkg.get("license_file")):
        return None
    workspace = Path(metadata["workspace_root"]).resolve()
    manifest = Path(pkg["manifest_path"]).resolve()
    if not manifest.is_relative_to(workspace):
        return None
    license_path = (manifest.parent / pkg["license_file"]).resolve()
    if license_path != (workspace.parent / "LICENSE").resolve():
        return None
    with license_path.open(encoding="utf-8-sig") as handle:
        title, version = handle.readline().strip(), handle.readline().strip()
    if title != "Kvalah Source Available License" or not version.startswith("Version "):
        return None
    return f"{title} {version.removeprefix('Version ')}"


def build_sbom(metadata, lock):
    packages = metadata["packages"]
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    checksums = {(pkg["name"], pkg["version"]): pkg["checksum"] for pkg in lock["package"]
                 if "checksum" in pkg}
    refs = {pkg["id"]: f"pkg:cargo/{pkg['name']}@{pkg['version']}" for pkg in packages}
    components = []
    inventories = []
    versions = defaultdict(list)
    for pkg in packages:
        name, version, source = pkg["name"], pkg["version"], pkg["source"]
        version_key = (name, version)
        reference = refs[pkg["id"]]
        node = nodes[pkg["id"]]
        info = {"type": "application" if name == "kvalah-ctl" else "library",
                "bom-ref": reference, "name": name, "version": version}
        license_value = pkg["license"]
        file_license = None
        if license_value:
            info["licenses"] = [{"expression": license_value.replace("/", " OR ")}]
        else:
            file_license = workspace_file_license(pkg, metadata)
            if file_license:
                license_value = file_license
                info["licenses"] = [{"license": {"name": file_license}}]
        if source:
            info["purl"] = reference
            info["hashes"] = [{"alg": "SHA-256", "content": checksums[version_key]}]
        components.append(info)
        versions[name].append(version)
        inventory = {
            "name": name, "version": version, "source": source, "license": license_value,
            "declared_msrv": pkg["rust_version"], "checksum_sha256": checksums.get(version_key),
            "workspace_member": pkg["id"] in metadata["workspace_members"],
            "resolved_features_unified": node["features"],
            "dependency_edges": [{"target": refs[dep["pkg"]], "rules": dep["dep_kinds"]}
                                 for dep in node["deps"]],
        }
        if file_license:
            # Repository-relative: audit artifacts must not expose local paths.
            inventory["license_file"] = "LICENSE"
        inventories.append(inventory)
    sbom = {
        "$schema": "https://cyclonedx.org/schema/bom-1.6.schema.json",
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {"component": {"type": "application", "bom-ref": "kvalah-rust01",
                                   "name": "Kvalah RUST-01", "version": "0.1.0"}},
        "components": components,
        "dependencies": [{"ref": "kvalah-rust01",
                          "dependsOn": [refs[member] for member in metadata["workspace_members"]]}] + [
            {"ref": refs[node["id"]], "dependsOn": sorted({refs[dep] for dep in node["dependencies"]})}
            for node in nodes.values()
        ],
    }
    return sbom, inventories, {name: sorted(items) for name, items in versions.items() if len(items) > 1}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oracle", type=Path)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("cargo_home", type=Path)
    parser.add_argument("advisory_revision")
    args = parser.parse_args()
    work = args.evidence / ".work"
    artifacts = args.evidence / "evidence"
    artifacts.mkdir(exist_ok=True)
    evidence_lock = artifacts / "Cargo.lock"
    shutil.copyfile(args.oracle / "rust/Cargo.lock", evidence_lock)
    lock = tomllib.loads(evidence_lock.read_text(encoding="utf-8"))
    metadata = read(work / "cargo-metadata.json")
    sbom, libraries, duplicates = build_sbom(metadata, lock)
    revisions = [(args.oracle.resolve(), "$WORKTREE"), (args.cargo_home.resolve(), "$CARGO_HOME")]
    write(artifacts / "cargo-metadata.json", portable(metadata, revisions))
    write(artifacts / "sbom.cdx.json", sbom)
    trees = ("cargo-tree-features.txt", "cargo-tree-duplicates.txt")
    for name in trees:
        body = (work / name).read_text(encoding="utf-8-sig")
        (artifacts / name).write_text(portable(body, revisions), encoding="utf-8")

    deny = []
    for line in (work / "cargo-deny.jsonl").read_text(encoding="utf-8-sig").splitlines():
        if line.startswith("{"):
            deny.append(json.loads(line))
    summary = next((row["fields"] for row in deny if row.get("type") == "summary"), None)
    status = "BLOCKED" if summary is None else "FAIL" if any(
        value["errors"] for value in summary.values()) else "PASS"
    (artifacts / "cargo-deny.jsonl").write_text(
        "".join(json.dumps(portable(row, revisions), ensure_ascii=False) + "\n" for row in deny),
        encoding="utf-8",
    )
    msrvs = [item["declared_msrv"] for item in libraries if item["declared_msrv"]]
    result = {
        "status": status, "cargo_lock_sha256": sha(evidence_lock),
        "workspace_msrv": "1.89", "tested_stable": "1.100.1",
        "declared_msrv_max": max(msrvs, key=lambda value: tuple(map(int, value.split(".")))),
        "dependencies_without_declared_msrv": [item["name"] for item in libraries if not item["declared_msrv"]],
        "licenses": sorted({item["license"] for item in libraries if item["license"]}),
        "feature_matrix": "evidence/cargo-tree-features.txt",
        "scope": "locked graph including test, build, and supported target-specific dependencies",
        "duplicate_versions": duplicates, "packages": libraries,
        "advisories": {"tool": "cargo-deny 0.22.2", "rustsec_database_commit": args.advisory_revision,
                       "checks": summary, "report": "evidence/cargo-deny.jsonl",
                       "resolved": [{"id": "RUSTSEC-2026-0620", "detected": "curve25519-dalek 4.1.3",
                                     "resolved": "curve25519-dalek 5.1.0", "direct": "ed25519-dalek 3.0.0"}]},
        "sbom": "evidence/sbom.cdx.json", "metadata": "evidence/cargo-metadata.json",
    }
    audit = args.evidence / "dependency-audit.json"
    write(audit, result)
    print(f"{status}: {len(libraries)} packages, lock {result['cargo_lock_sha256']}")
    return status != "PASS"


if __name__ == "__main__":
    raise SystemExit(main())
