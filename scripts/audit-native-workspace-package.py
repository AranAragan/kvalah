#!/usr/bin/env python3
"""Verify ZIP payload and notice bytes, then describe the finalized package."""

import argparse
import hashlib
import json
import re
import stat
import unicodedata
import zipfile
from pathlib import Path, PurePosixPath

from workspace_notice_manifest import NOTICE_SCHEMA, distribution_license, git_blob, render_notices, verify_reviewed_notices

NOTICE_SOURCES = Path(__file__).resolve().parents[1] / "packaging/third-party/workspace-notices/NOTICE-SOURCES.json"
MAC_APP = "Kvalah Workspace.app"


def member_name(name):
    parts = name.rstrip("/").split("/")
    if "\\" in name or any(
        part in {"", ".", ".."} or ":" in part or any(ord(char) < 32 for char in part)
        for part in parts
    ):
        raise ValueError(f"unsafe archive member: {name!r}")
    return name.rstrip("/")


def read_json(archive, name):
    return json.loads(archive.read(name))


def verify_notices(archive, prefix, hashes, windows, build):
    inventory = read_json(archive, prefix + "dependencies.json")
    sbom = read_json(archive, prefix + "SBOM.cdx.json")
    if sbom["bomFormat"] != "CycloneDX" or prefix + "THIRD_PARTY_NOTICES.md" not in hashes:
        raise ValueError("missing CycloneDX SBOM or distribution notices")
    components = {component["purl"]: component for component in sbom["components"]}
    if len(components) != len(sbom["components"]):
        raise ValueError("duplicate SBOM component")
    cargo_packages = {
        f"{component['name']}-{component['version']}": component
        for purl, component in components.items()
        if purl == f"pkg:cargo/{component['name']}@{component['version']}"
    }
    cargo_components = len(components) - int(windows)
    if not cargo_packages or set(cargo_packages) != set(inventory["packages"]) or len(cargo_packages) != cargo_components:
        raise ValueError("Cargo inventory and SBOM contain different components")
    modern = inventory.get("schema") == NOTICE_SCHEMA
    if build >= 19 and not modern:
        raise ValueError("missing current Workspace notice inventory schema")
    source_notices = json.loads(NOTICE_SOURCES.read_text(encoding="utf-8"))
    locked_reviews = source_notices.get("_locked_crate_reviews", {})
    if modern:
        if archive.read(prefix + "THIRD_PARTY_NOTICES.md") != render_notices(inventory).encode():
            raise ValueError("THIRD_PARTY_NOTICES does not describe the packaged inventory")
        target = "win-x64" if windows else "mac-arm64"
        if any(target in review.get("targets", []) and package not in cargo_packages
               for package, review in locked_reviews.items()):
            raise ValueError("reviewed dependency missing from target inventory")
    blocked = []
    expected = set()
    metadata = {prefix + name for name in ("dependencies.json", "SBOM.cdx.json", "THIRD_PARTY_NOTICES.md")}
    for package, record in inventory["packages"].items():
        review = locked_reviews.get(package)
        archived_review = review if modern or review is None else {
            key: value for key, value in review.items() if key != "targets"
        }
        if record.get("locked_crate_review") != archived_review:
            raise ValueError(f"locked notice review differs from release tooling: {package}")
        if review and review["status"] == "blocked_attribution":
            blocked.append(package)
        if modern:
            license_id = record["license"]
            declared = cargo_packages[package].get("licenses", [])
            accepted = ([{"expression": license_id}], [{"license": {"name": license_id}}]) if license_id else ([],)
            if declared not in accepted:
                raise ValueError(f"SBOM license declaration differs: {package}")
            selected = distribution_license(review, license_id, package)
            properties = [
                prop["value"] for prop in cargo_packages[package].get("properties", [])
                if prop["name"] == "kvalah:distribution-license"
            ]
            if record.get("distribution_license") != selected or properties != ([selected] if selected else []):
                raise ValueError(f"unexpected distribution license selection: {package}")
            verify_reviewed_notices(review, record["notices"], package)
            for relative, proof in source_notices.get(package, {}).items():
                actual = record["notices"].get(relative, {})
                if any(actual.get(key) != proof[key] for key in ("origin", "git_blob_sha1")):
                    raise ValueError(f"pinned upstream notice missing or changed: {package}/{relative}")
        for relative, proof in record["notices"].items():
            member = prefix + member_name(f"{package}/{relative}")
            expected.add(member)
            if hashes.get(member) != proof["sha256"]:
                raise ValueError(f"package notice missing or changed: {member}")
            if modern and "git_blob_sha1" in proof and git_blob(archive.read(member)) != proof["git_blob_sha1"]:
                raise ValueError(f"notice bytes differ from the pinned Git blob: {member}")
    for relative, proof in inventory["license_text_references"].items():
        member = prefix + "license-terms/" + member_name(relative)
        expected.add(member)
        if hashes.get(member) != proof["sha256"]:
            raise ValueError(f"SPDX reference missing or changed: {member}")
    sdk = inventory.get("native_sdk_evidence", {}).get("Microsoft.Web.WebView2")
    if bool(sdk) != windows:
        raise ValueError("unexpected WebView2 SDK inventory for package target")
    if sdk:
        if set(sdk["notices"]) != {"LICENSE.txt", "NOTICE.txt"}:
            raise ValueError("missing required WebView2 notices")
        sdk_prefix = prefix + f"Microsoft.Web.WebView2-{member_name(sdk['version'])}/"
        for relative, sha in sdk["notices"].items():
            member = sdk_prefix + member_name(relative)
            expected.add(member)
            if hashes.get(member) != sha:
                raise ValueError(f"WebView2 notice missing or changed: {member}")
        metadata.add(sdk_prefix + "SDK-PROVENANCE.json")
        proof = read_json(archive, sdk_prefix + "SDK-PROVENANCE.json")
        source_proof = NOTICE_SOURCES.parent / f"Microsoft.Web.WebView2-{sdk['version']}" / "SDK-PROVENANCE.json"
        if proof != json.loads(source_proof.read_text(encoding="utf-8")) or (
            proof["local_static_lib_sha256"], proof["version"], proof["notices"]
        ) != (sdk["local_library_sha256"], sdk["version"], sdk["notices"]):
            raise ValueError("WebView2 static library provenance mismatch")
        component = components.get(f"pkg:nuget/Microsoft.Web.WebView2@{sdk['version']}", {})
        if {"alg": "SHA-256", "content": sdk["local_library_sha256"]} not in component.get("hashes", []):
            raise ValueError("WebView2 package or pinned SDK hash absent from SBOM")
        if modern and component.get("licenses") != [{"expression": "BSD-3-Clause"}]:
            raise ValueError("unexpected WebView2 SDK license declaration")
    if modern and {name for name in hashes if name.startswith(prefix)} != expected | metadata:
        raise ValueError("untracked or missing files in third-party notices")
    missing = sorted(package for package, record in inventory["packages"].items() if not record["notices"])
    if missing != sorted(inventory["missing_notice_text"]):
        raise ValueError("notice gaps disagree with packaged inventory")
    return {"cargo_packages": len(inventory["packages"]), "sbom_components": len(components),
            "notice_files_verified": len(expected), "missing_notice_text": missing,
            "blocked_attribution": sorted(blocked)}


def verify_approved_notices(directory, prefix, hashes):
    if not directory.is_dir():
        raise ValueError("Approved notice directory is missing")
    expected = {}
    for path in directory.rglob("*"):
        if path.is_symlink():
            raise ValueError(f"Linked file in approved notice directory: {path.name}")
        if path.is_file():
            name = prefix + path.relative_to(directory).as_posix()
            with path.open("rb") as stream:
                expected[name] = hashlib.file_digest(stream, "sha256").hexdigest()
    observed = {name: sha for name, sha in hashes.items() if name.startswith(prefix)}
    if expected != observed:
        raise ValueError("Packaged notices differ from the approved notice directory")


def audit(path, target, expected_sha256=None, *, approved_notices=None, source_archive=None):
    windows = target == "win-x64"
    app_root = "" if windows else MAC_APP + "/Contents/"
    resources = "" if windows else app_root + "Resources/"
    binaries = ("Kvalah.exe", "kvalah-desktop.exe") if windows else (
        app_root + "MacOS/Kvalah", app_root + "MacOS/kvalah-desktop"
    )
    hashes = {}
    seen = {}
    with path.open("rb") as package:
        archive_bytes = package.seek(0, 2)
        package.seek(0)
        sha256 = hashlib.file_digest(package, "sha256").hexdigest()
        if expected_sha256 and sha256 != expected_sha256.lower():
            raise ValueError("Approved archive SHA-256 does not match")
        package.seek(0)
        with zipfile.ZipFile(package) as archive:
            notices, source = verify_payload(archive, hashes, seen, windows, resources, binaries, app_root)
    if approved_notices is not None:
        verify_approved_notices(approved_notices, resources + "third-party/", hashes)
    if source_archive is not None:
        with source_archive.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != source["source_sha256"]:
                raise ValueError("Source archive SHA-256 does not match the package manifest")

    provenance_keys = ("version", "build", "candidate_commit", "candidate_tree", "source_archive",
                       "source_sha256", "license_sha256")
    return {
        "schema": "kvalah-workspace-package-audit/1",
        "target": target,
        **{key: source[key] for key in provenance_keys},
        "archive": path.name, "archive_sha256": sha256, "archive_bytes": archive_bytes,
        "binaries": {binary: hashes[binary] for binary in binaries},
        "notices": notices, "files": hashes,
    }


def verify_payload(archive, hashes, seen, windows, resources, binaries, app_root):
    for info in archive.infolist():
        name = member_name(info.filename)
        key = unicodedata.normalize("NFC", name.casefold())
        if key in seen:
            raise ValueError(f"duplicate archive member: {name}")
        seen[key] = info.is_dir()
        if windows and any(
            part.endswith((" ", "."))
            or re.fullmatch(r"(?i:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])", part.split(".")[0])
            for part in PurePosixPath(name).parts
        ):
            raise ValueError(f"unsafe Windows path: {name}")
        mode = info.external_attr >> 16
        file_type = stat.S_IFMT(mode)
        expected_type = stat.S_IFDIR if info.is_dir() else stat.S_IFREG
        if file_type not in ({0, expected_type} if windows else {expected_type}):
            raise ValueError(f"non-regular archive member: {name}")
        if not windows:
            if key != MAC_APP.casefold() and not name.startswith(app_root):
                if name != MAC_APP + "/Contents":
                    raise ValueError(f"unexpected macOS archive member: {name}")
            if name in binaries and (info.create_system != 3 or mode & 0o111 != 0o111):
                raise ValueError(f"missing Mach-O execute permissions: {name}")
        if not info.is_dir():
            with archive.open(info) as stream:
                hashes[name] = hashlib.file_digest(stream, "sha256").hexdigest()

    for key in seen:
        if any(seen.get(parent.as_posix()) is False for parent in PurePosixPath(key).parents):
            raise ValueError(f"archive file used as a directory: {key}")

    source = read_json(archive, "BUILD-MANIFEST.json" if windows else resources + "build-source.json")
    if not re.fullmatch(r"[a-f0-9]{64}", source["source_sha256"]):
        raise ValueError("invalid source archive SHA-256 in package manifest")
    for field in ("candidate_commit", "candidate_tree"):
        if not re.fullmatch(r"[a-f0-9]{40}", source[field]):
            raise ValueError(f"invalid source {field}")
    if source["version"] != "0.10.0" or type(source["build"]) is not int or source["build"] <= 0:
        raise ValueError("invalid Workspace product or build version")
    if windows:
        if source["signature"] != "unsigned_candidate":
            raise ValueError("expected an unsigned candidate provenance manifest")
        payload = {name: sha for name, sha in hashes.items() if name != "BUILD-MANIFEST.json"}
        if payload != source["files"]:
            raise ValueError("Windows package bytes differ from inner manifest")
    if any(binary not in hashes for binary in binaries):
        raise ValueError("missing Workspace or service executable")
    if hashes.get(resources + "LICENSE") != source["license_sha256"]:
        raise ValueError("Kvalah application license does not match the pinned source")
    if resources + "historical-licenses/kvalah/LICENSE-MIT" not in hashes:
        raise ValueError("missing historical license")
    return verify_notices(archive, resources + "third-party/", hashes, windows, source["build"]), source


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--target", choices=("win-x64", "mac-arm64"), required=True)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--expected-sha256")
    parser.add_argument("--require-complete", action="store_true")
    parser.add_argument("--expected-commit")
    parser.add_argument("--expected-tree")
    parser.add_argument("--approved-notices", type=Path, help="independently collected notice directory")
    parser.add_argument("--source-archive", type=Path, help="independent source archive to verify")
    args = parser.parse_args()
    try:
        result = audit(args.archive, args.target, args.expected_sha256,
                       approved_notices=args.approved_notices, source_archive=args.source_archive)
        if any(expected and result[field] != expected.lower() for field, expected in (
            ("candidate_commit", args.expected_commit), ("candidate_tree", args.expected_tree),
        )):
            raise ValueError("Approved source revision does not match")
    except (OSError, KeyError, ValueError, zipfile.BadZipFile) as error:
        parser.exit(2, f"{error}\n")
    with args.report.open("x", encoding="utf-8") as stream:
        stream.write(json.dumps(result, indent=2, sort_keys=True) + "\n")
    if args.require_complete and any(result["notices"][gate] for gate in ("missing_notice_text", "blocked_attribution")):
        parser.exit(3, "BLOCKED_NOTICE_PROVENANCE\n")


if __name__ == "__main__":
    main()
