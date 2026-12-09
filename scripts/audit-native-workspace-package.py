#!/usr/bin/env python3
"""Verify ZIP payload and notice bytes, then describe the finalized package."""

import argparse
import hashlib
import json
import re
import stat
import zipfile
from pathlib import Path, PurePosixPath


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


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


def verify_notices(archive, prefix, hashes):
    inventory = read_json(archive, prefix + "dependencies.json")
    sbom = read_json(archive, prefix + "SBOM.cdx.json")
    components = {component["purl"] for component in sbom["components"]}
    cargo_packages = {
        f"{component['name']}-{component['version']}"
        for component in sbom["components"]
        if component["purl"] == f"pkg:cargo/{component['name']}@{component['version']}"
    }
    expected = set()
    for package, record in inventory["packages"].items():
        if package not in cargo_packages:
            raise ValueError(f"cargo component missing from SBOM: {package}")
        for relative, proof in record["notices"].items():
            member = prefix + member_name(f"{package}/{relative}")
            expected.add(member)
            if hashes.get(member) != proof["sha256"]:
                raise ValueError(f"package notice missing or changed: {member}")
    for relative, proof in inventory["license_text_references"].items():
        member = prefix + "license-terms/" + member_name(relative)
        expected.add(member)
        if hashes.get(member) != proof["sha256"]:
            raise ValueError(f"SPDX reference missing or changed: {member}")
    sdk = inventory.get("native_sdk_evidence", {}).get("Microsoft.Web.WebView2")
    if sdk:
        sdk_prefix = prefix + f"Microsoft.Web.WebView2-{sdk['version']}/"
        for relative, sha in sdk["notices"].items():
            member = sdk_prefix + member_name(relative)
            expected.add(member)
            if hashes.get(member) != sha:
                raise ValueError(f"WebView2 notice missing or changed: {member}")
        proof = read_json(archive, sdk_prefix + "SDK-PROVENANCE.json")
        if proof["local_static_lib_sha256"] != sdk["local_library_sha256"]:
            raise ValueError("WebView2 static library provenance mismatch")
        if f"pkg:nuget/Microsoft.Web.WebView2@{sdk['version']}" not in components:
            raise ValueError("WebView2 package absent from SBOM")
    missing = sorted(package for package, record in inventory["packages"].items() if not record["notices"])
    if missing != sorted(inventory["missing_notice_text"]):
        raise ValueError("notice gaps disagree with packaged inventory")
    return {"cargo_packages": len(inventory["packages"]), "sbom_components": len(components),
            "notice_files_verified": len(expected), "missing_notice_text": missing}


def audit(path, target):
    windows = target == "win-x64"
    app_root = "" if windows else "Kvalah Workspace.app/Contents/"
    resources = "" if windows else app_root + "Resources/"
    binaries = ("Kvalah.exe", "kvalah-desktop.exe") if windows else (
        app_root + "MacOS/Kvalah", app_root + "MacOS/kvalah-desktop"
    )
    hashes = {}
    seen = set()
    with zipfile.ZipFile(path) as archive:
        for info in archive.infolist():
            name = member_name(info.filename)
            key = name.casefold()
            if key in seen:
                raise ValueError(f"duplicate archive member: {name}")
            seen.add(key)
            if info.is_dir():
                continue
            if windows and any(
                part.endswith((" ", "."))
                or re.fullmatch(r"(?i:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])", part.split(".")[0])
                for part in PurePosixPath(name).parts
            ):
                raise ValueError(f"unsafe Windows path: {name}")
            if windows and stat.S_ISLNK(info.external_attr >> 16):
                raise ValueError(f"symbolic link in Windows package: {name}")
            with archive.open(info) as stream:
                hashes[name] = hashlib.file_digest(stream, "sha256").hexdigest()

        source = read_json(archive, "BUILD-MANIFEST.json" if windows else resources + "build-source.json")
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
        notices = verify_notices(archive, resources + "third-party/", hashes)

    provenance_keys = ("version", "build", "candidate_commit", "candidate_tree", "source_archive",
                       "source_sha256", "license_sha256")
    return {
        "schema": "kvalah-workspace-package-audit/1",
        "target": target,
        **{key: source[key] for key in provenance_keys},
        "archive": path.name, "archive_sha256": digest(path), "archive_bytes": path.stat().st_size,
        "binaries": {binary: hashes[binary] for binary in binaries},
        "notices": notices, "files": hashes,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--target", choices=("win-x64", "mac-arm64"), required=True)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--expected-sha256")
    parser.add_argument("--require-complete", action="store_true")
    args = parser.parse_args()
    if args.expected_sha256 and digest(args.archive) != args.expected_sha256.lower():
        parser.exit(2, "Approved archive SHA-256 does not match\n")
    try:
        result = audit(args.archive, args.target)
    except (OSError, KeyError, ValueError, zipfile.BadZipFile) as error:
        parser.exit(2, f"{error}\n")
    with args.report.open("x", encoding="utf-8") as stream:
        stream.write(json.dumps(result, indent=2, sort_keys=True) + "\n")
    if args.require_complete and result["notices"]["missing_notice_text"]:
        parser.exit(3, "BLOCKED_NOTICE_PROVENANCE\n")


if __name__ == "__main__":
    main()
