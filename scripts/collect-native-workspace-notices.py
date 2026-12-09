#!/usr/bin/env python3
"""Collect the exact candidate's dependency and license inventory."""

import hashlib
import json
import re
import sys
import tomllib
from pathlib import Path


def collect_webview2(registry, supplementary, output):
    sdk_label = "Microsoft.Web.WebView2-1.0.3650.58"
    sdk = supplementary / sdk_label
    provenance = (sdk / "SDK-PROVENANCE.json").read_bytes()
    proof = json.loads(provenance)
    library = (registry / proof["crate"] / "x64/WebView2LoaderStatic.lib").read_bytes()
    if hashlib.sha256(library).hexdigest() != proof["local_static_lib_sha256"]:
        raise ValueError("locked WebView2 x64 loader differs from the verified Microsoft SDK")
    target = output / sdk_label
    target.mkdir()
    for name in ("LICENSE.txt", "NOTICE.txt"):
        data = (sdk / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != proof["notices"][name]:
            raise ValueError(f"WebView2 SDK notice bytes differ: {name}")
        (target / name).write_bytes(data)
    (target / "SDK-PROVENANCE.json").write_bytes(provenance)
    return {
        "version": proof["version"],
        "distribution": "x64 loader statically linked in Kvalah.exe",
        "local_library_sha256": proof["local_static_lib_sha256"],
        "notices": proof["notices"],
    }


def main():
    source, registry, output, *graphs = [Path(arg).resolve() for arg in sys.argv[1:]]
    output.mkdir()
    supplementary = source / "packaging/third-party/workspace-notices"
    provenance = json.loads((supplementary / "NOTICE-SOURCES.json").read_text(encoding="utf-8"))
    reviews = provenance.get("_locked_crate_reviews", {})
    locked = {}
    for lock_path in (source / "rust/Cargo.lock", source / "rust/ui/Cargo.lock"):
        for package in tomllib.loads(lock_path.read_text(encoding="utf-8"))["package"]:
            checksum = package.get("checksum")
            if checksum:
                locked.setdefault(f"{package['name']}-{package['version']}", set()).add(checksum)
    active = set()
    for graph in graphs:
        for line in graph.read_text(encoding="utf-8-sig").splitlines():
            match = re.match(r"^([a-zA-Z_][a-zA-Z0-9_-]*) v([a-zA-Z0-9.+-]+)", line)
            if match:
                active.add(match.groups())
    inventory = {}
    components = []
    for name, version in sorted(active):
        package_id = f"{name}-{version}"
        crate = registry / package_id
        if package_id == "dioxus-desktop-0.7.10":
            crate = source / "rust/ui/vendor/dioxus-desktop"
        manifest = crate / "Cargo.toml"
        if not manifest.is_file():
            if name.startswith("kvalah-"):
                continue
            raise FileNotFoundError(f"locked dependency is absent from registry: {package_id}")
        package = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
        notices = {}

        def add(relative, raw, origin, git_blob=None):
            location = output / package_id / relative
            location.parent.mkdir(parents=True, exist_ok=True)
            location.write_bytes(raw)
            notice = {"sha256": hashlib.sha256(raw).hexdigest(), "origin": origin}
            if git_blob:
                notice["git_blob_sha1"] = git_blob
            notices[relative] = notice

        for folder in (crate, crate / "aws-lc", crate / "LICENSES"):
            if not folder.is_dir():
                continue
            for notice in sorted(folder.iterdir()):
                if notice.is_file() and (folder.name == "LICENSES" or notice.name.upper().startswith(
                    ("LICENSE", "NOTICE", "COPYING", "COPYRIGHT")
                )):
                    add(notice.relative_to(crate).as_posix(), notice.read_bytes(), "locked-source")
        declared = package.get("license-file")
        if declared and (crate / declared).is_file() and declared not in notices:
            add(Path(declared).name, (crate / declared).read_bytes(), "locked-source")
        for relative, proof in provenance.get(package_id, {}).items():
            data = (supplementary / package_id / relative).read_bytes()
            git_blob = hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()
            if git_blob != proof["git_blob_sha1"]:
                raise ValueError(f"upstream notice bytes differ: {package_id}/{relative}")
            add(relative, data, proof["origin"], git_blob)
            if "scope" in proof:
                notices[relative]["scope"] = proof["scope"]
        if not notices and version == "0.7.10":
            vcs = crate / ".cargo_vcs_info.json"
            origin = package.get("repository", "").lower().rstrip("/")
            upstream = "https://github.com/dioxuslabs/dioxus"
            if (
                (origin == upstream or origin.startswith(upstream + "/tree/"))
                and vcs.is_file()
                and json.loads(vcs.read_text(encoding="utf-8"))["git"]["sha1"]
                    == "57d6794ad60b949e5bd8aa282f6f8c3dc97a365e"
            ):
                for notice in sorted((source / "rust/ui/vendor/dioxus-desktop").glob("LICENSE-*")):
                    add(notice.name, notice.read_bytes(), "dioxus-0.7.10-upstream-root")
        license_id = package.get("license", "").replace("MIT/Apache-2.0", "MIT OR Apache-2.0")
        review = reviews.get(package_id)
        if review:
            if locked.get(package_id) != {review["crate_sha256"]} or (
                package.get("repository"), license_id
            ) != (review["repository"], review["declared_license"]):
                raise ValueError(f"reviewed crate identity changed: {package_id}")
            if review["revision_evidence"] == "crate_cargo_vcs_info":
                vcs = json.loads((crate / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
                if vcs["git"]["sha1"] != review["revision"]:
                    raise ValueError(f"reviewed crate revision changed: {package_id}")
            if review["status"] == "blocked_attribution" and notices:
                raise ValueError(f"Review the new notice provenance explicitly: {package_id}")
            if review["status"] == "apache_2_redistribution":
                if license_id != "MIT OR Apache-2.0" or review["upstream_notice_paths"]:
                    raise ValueError(f"Apache distribution review no longer applies: {package_id}")
                proof = review["notice"]
                data = (supplementary / "license-terms" / proof["reference"]).read_bytes()
                blob = hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()
                if blob != proof["git_blob_sha1"]:
                    raise ValueError(f"reviewed license text changed: {package_id}")
                add("LICENSE-APACHE-2.0.txt", data, proof["origin"], blob)
                notices["LICENSE-APACHE-2.0.txt"]["scope"] = "declared_apache_2_distribution_license"
        inventory[package_id] = {"license": license_id or declared, "notices": notices}
        if review:
            inventory[package_id]["locked_crate_review"] = review
        component = {"type": "library", "name": name, "version": version,
            "purl": f"pkg:cargo/{name}@{version}", "bom-ref": f"pkg:cargo/{name}@{version}"}
        if license_id:
            component["licenses"] = [{"expression": license_id}]
        elif declared:
            component["licenses"] = [{"license": {"name": declared}}]
        if review and review["status"] == "apache_2_redistribution":
            component["properties"] = [{"name": "kvalah:distribution-license", "value": "Apache-2.0"}]
        components.append(component)

    unresolved = [key for key, entry in inventory.items() if not entry["notices"]]
    report = {"packages": inventory, "missing_notice_text": unresolved,
              "native_components": ["Microsoft WebView2 Loader (Windows)", "WKWebView (macOS system)"]}
    terms = supplementary / "license-terms"
    references = json.loads((terms / "LICENSE-TERMS.json").read_text(encoding="utf-8"))
    report["license_text_references"] = {}
    (output / "license-terms").mkdir()
    for name, proof in sorted(references.items()):
        raw = (terms / name).read_bytes()
        blob = hashlib.sha1(f"blob {len(raw)}\0".encode() + raw).hexdigest()
        if blob != proof["git_blob_sha1"]:
            raise ValueError(f"reference license bytes differ: {name}")
        (output / "license-terms" / name).write_bytes(raw)
        report["license_text_references"][name] = {
            **proof, "sha256": hashlib.sha256(raw).hexdigest()
        }
    if "webview2-com-sys-0.38.2" in inventory:
        sdk = collect_webview2(registry, supplementary, output)
        report["native_sdk_evidence"] = {"Microsoft.Web.WebView2": sdk}
        components.append({
            "type": "library", "name": "Microsoft.Web.WebView2", "version": sdk["version"],
            "licenses": [{"expression": "BSD-3-Clause"}],
            "purl": f"pkg:nuget/Microsoft.Web.WebView2@{sdk['version']}",
            "hashes": [{"alg": "SHA-256", "content": sdk["local_library_sha256"]}],
            "properties": [{"name": "kvalah:artifact", "value": "build/native/x64/WebView2LoaderStatic.lib"}],
        })
    (output / "dependencies.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    (output / "SBOM.cdx.json").write_text(json.dumps({
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {"component": {"type": "application", "name": "Kvalah Workspace", "version": "0.10.0"}},
        "components": components,
    }, indent=2) + "\n", encoding="utf-8")
    text = ["# Kvalah Workspace · third-party notices", "",
        "Dependency declarations and supplied notices for this locked build.", "",
        "| Package | License declaration | Notice files |", "| --- | --- | --- |"]
    for key, entry in inventory.items():
        filenames = ", ".join(sorted(entry["notices"])) or "upstream text pending"
        text.append(f"| {key} | {entry['license'] or 'unresolved'} | {filenames} |")
    text.extend([
        "", "The license-terms directory contains reference text from SPDX.",
        "Reference texts do not replace missing package-specific notices or attribution.",
        "The WebView2 Runtime and WKWebView are supplied by their respective platform vendors.",
    ])
    if "native_sdk_evidence" in report:
        text.extend(["Windows includes the statically linked WebView2 1.0.3650.58 x64 loader.",
            "The Microsoft.Web.WebView2-1.0.3650.58 directory contains the matching SDK license and notices."])
    text.append("")
    (output / "THIRD_PARTY_NOTICES.md").write_text("\n".join(text), encoding="utf-8")
    print(json.dumps({"packages": len(inventory), "notice_texts_missing": unresolved}))


if __name__ == "__main__":
    main()
