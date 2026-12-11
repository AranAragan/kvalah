#!/usr/bin/env python3
"""Collect the exact candidate's dependency and license inventory."""

import hashlib
import json
import re
import sys
import tarfile
import tomllib
from pathlib import Path, PurePosixPath

from workspace_notice_manifest import (
    NOTICE_SCHEMA, apply_mit_review, distribution_license, git_blob, missing_notice_text,
    render_notices, verify_reviewed_notices,
)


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


def notice_inputs(names, read):
    package = tomllib.loads(read("Cargo.toml").decode())["package"]
    notices = {}
    for name in sorted(names):
        path = PurePosixPath(name)
        if path.parent == PurePosixPath("LICENSES") or (
            path.parent in (PurePosixPath("."), PurePosixPath("aws-lc"))
            and path.name.upper().startswith(("LICENSE", "LICENCE", "NOTICE", "COPYING", "COPYRIGHT"))
        ):
            notices[name] = read(name)
    declared = package.get("license-file")
    if declared in names and declared not in notices:
        name = PurePosixPath(declared).name
        data = read(declared)
        if name in notices and notices[name] != data:
            raise ValueError(f"declared license conflicts with an included notice: {declared}")
        notices[name] = data
    vcs = json.loads(read(".cargo_vcs_info.json")) if ".cargo_vcs_info.json" in names else None
    return package, notices, vcs


def locked_crate_inputs(registry, package_id, checksums):
    cache = registry.parents[1] / "cache" / registry.name / f"{package_id}.crate"
    with cache.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() not in checksums:
            raise ValueError(f"locked crate archive bytes changed: {package_id}")
        stream.seek(0)
        with tarfile.open(fileobj=stream, mode="r:gz") as archive:
            prefix = f"{package_id}/"
            members = {}
            for member in archive:
                if not member.isfile():
                    continue
                name = member.name.removeprefix(prefix)
                if (name == member.name or ".." in PurePosixPath(name).parts
                        or name in members or not name or name.startswith("/")):
                    raise ValueError(f"unexpected file in locked crate: {package_id}/{member.name}")
                members[name] = member

            def read(name):
                with archive.extractfile(members[name]) as file:
                    return file.read()

            return notice_inputs(members, read)


def main():
    source, registry, output, *graphs = [Path(arg).resolve() for arg in sys.argv[1:]]
    output.mkdir()
    supplementary = source / "packaging/third-party/workspace-notices"
    provenance = json.loads((supplementary / "NOTICE-SOURCES.json").read_text(encoding="utf-8"))
    reviews = provenance.get("_locked_crate_reviews", {})
    mit_policies = provenance.get("_mit_review_policies", {})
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
        if package_id == "dioxus-desktop-0.7.10":
            crate = source / "rust/ui/vendor/dioxus-desktop"
            names = {path.relative_to(crate).as_posix() for path in crate.rglob("*") if path.is_file()}
            package, original_notices, vcs = notice_inputs(names, lambda name: (crate / name).read_bytes())
        elif package_id in locked:
            package, original_notices, vcs = locked_crate_inputs(registry, package_id, locked[package_id])
        elif name.startswith("kvalah-"):
            continue
        else:
            raise ValueError(f"dependency is not in the registry lockfiles: {package_id}")
        if (package["name"], package["version"]) != (name, version):
            raise ValueError(f"locked crate manifest identity changed: {package_id}")
        notices = {}

        def add(relative, raw, origin, blob=None):
            location = output / package_id / relative
            location.parent.mkdir(parents=True, exist_ok=True)
            location.write_bytes(raw)
            notice = {"sha256": hashlib.sha256(raw).hexdigest(), "origin": origin}
            if blob:
                notice["git_blob_sha1"] = blob
            notices[relative] = notice

        for relative, raw in original_notices.items():
            add(relative, raw, "locked-source")
        declared = package.get("license-file")
        review = apply_mit_review(reviews.get(package_id), mit_policies.get(package_id))
        approved_mit = review.get("verified_mit_notices", {}) if review else {}
        supplemental = provenance.get(package_id, {})
        additional = {**supplemental, **approved_mit, **(review or {}).get("scoped_notices", {})}
        for relative, proof in sorted(additional.items()):
            source_path = proof.get("source_path", f"{package_id}/{relative}")
            data = (supplementary / source_path).read_bytes()
            blob = git_blob(data)
            if blob != proof["git_blob_sha1"]:
                raise ValueError(f"upstream notice bytes differ: {package_id}/{relative}")
            if relative in notices and hashlib.sha256(data).hexdigest() != notices[relative]["sha256"]:
                raise ValueError(f"upstream notice would replace a published file: {package_id}/{relative}")
            add(relative, data, proof["origin"], blob)
            if "scope" in proof:
                notices[relative]["scope"] = proof["scope"]
        if not notices and version == "0.7.10":
            origin = package.get("repository", "").lower().rstrip("/")
            upstream = "https://github.com/dioxuslabs/dioxus"
            if (
                (origin == upstream or origin.startswith(upstream + "/tree/"))
                and vcs is not None
                and vcs["git"]["sha1"] == "57d6794ad60b949e5bd8aa282f6f8c3dc97a365e"
            ):
                for notice in sorted((source / "rust/ui/vendor/dioxus-desktop").glob("LICENSE-*")):
                    add(notice.name, notice.read_bytes(), "dioxus-0.7.10-upstream-root")
        license_id = package.get("license", "").replace("MIT/Apache-2.0", "MIT OR Apache-2.0")
        selected_license = distribution_license(review, license_id, package_id)
        if review:
            if locked.get(package_id) != {review["crate_sha256"]} or (
                package.get("repository"), license_id
            ) != (review["repository"], review["declared_license"]):
                raise ValueError(f"reviewed crate identity changed: {package_id}")
            if review["revision_evidence"] == "crate_cargo_vcs_info":
                if not vcs or vcs["git"]["sha1"] != review["revision"]:
                    raise ValueError(f"reviewed crate revision changed: {package_id}")
            if selected_license == "Apache-2.0":
                proof = review["notice"]
                data = (supplementary / "license-terms" / proof["reference"]).read_bytes()
                blob = git_blob(data)
                if blob != proof["git_blob_sha1"]:
                    raise ValueError(f"reviewed license text changed: {package_id}")
                add("LICENSE-APACHE-2.0.txt", data, proof["origin"], blob)
                notices["LICENSE-APACHE-2.0.txt"]["scope"] = "declared_apache_2_distribution_license"
        verify_reviewed_notices(review, notices, package_id)
        inventory[package_id] = {"license": license_id or declared, "notices": notices}
        if review:
            inventory[package_id]["locked_crate_review"] = review
        component = {"type": "library", "name": name, "version": version,
            "purl": f"pkg:cargo/{name}@{version}", "bom-ref": f"pkg:cargo/{name}@{version}"}
        if license_id:
            component["licenses"] = [{"expression": license_id}]
        elif declared:
            component["licenses"] = [{"license": {"name": declared}}]
        if selected_license:
            inventory[package_id]["distribution_license"] = selected_license
            component["properties"] = [{"name": "kvalah:distribution-license", "value": selected_license}]
        if review and review["status"] == "mit_review_required":
            component["properties"] = [{"name": "kvalah:license-status", "value": "REVIEW_REQUIRED"}]
        components.append(component)

    unresolved = missing_notice_text(inventory)
    report = {"schema": NOTICE_SCHEMA, "packages": inventory, "missing_notice_text": unresolved,
              "native_components": ["Microsoft WebView2 Loader (Windows)", "WKWebView (macOS system)"]}
    terms = supplementary / "license-terms"
    references = json.loads((terms / "LICENSE-TERMS.json").read_text(encoding="utf-8"))
    report["license_text_references"] = {}
    (output / "license-terms").mkdir()
    for name, proof in sorted(references.items()):
        raw = (terms / name).read_bytes()
        blob = git_blob(raw)
        if blob != proof["git_blob_sha1"]:
            raise ValueError(f"reference license bytes differ: {name}")
        (output / "license-terms" / name).write_bytes(raw)
        report["license_text_references"][name] = {
            **proof, "sha256": hashlib.sha256(raw).hexdigest()
        }
    for package_id, record in inventory.items():
        review = record.get("locked_crate_review", {})
        if review.get("status") == "mit_review_required" and review["permission_reference"] not in references:
            raise ValueError(f"MIT permission reference is required for {package_id}")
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
    (output / "dependencies.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")
    (output / "SBOM.cdx.json").write_text(json.dumps({
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {"component": {"type": "application", "name": "Kvalah Workspace", "version": "0.10.0"}},
        "components": components,
    }, indent=2) + "\n", encoding="utf-8", newline="\n")
    (output / "THIRD_PARTY_NOTICES.md").write_text(render_notices(report), encoding="utf-8", newline="\n")
    print(json.dumps({"packages": len(inventory), "notice_texts_missing": unresolved}))


if __name__ == "__main__":
    main()
