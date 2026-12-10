"""Shared serialization and review rules for the Workspace notice inventory."""

import hashlib


NOTICE_SCHEMA = "kvalah-workspace-notices/2"


def git_blob(raw):
    return hashlib.sha1(f"blob {len(raw)}\0".encode() + raw).hexdigest()


def distribution_license(review, license_id, package):
    if review is None:
        return None
    if review["declared_license"] != license_id:
        raise ValueError(f"reviewed license declaration changed: {package}")
    match review["status"]:
        case "blocked_attribution":
            return None
        case "apache_2_redistribution" if license_id == "MIT OR Apache-2.0":
            if not review["upstream_notice_paths"]:
                return "Apache-2.0"
        case "mit_redistribution" if license_id == "MIT":
            if review.get("verified_mit_notices"):
                return "MIT"
    raise ValueError(f"invalid notice policy for {package}")


def verify_reviewed_notices(review, notices, package):
    if review is None:
        return
    if review["status"] == "mit_redistribution":
        for name, proof in review["verified_mit_notices"].items():
            actual = notices.get(name, {})
            if any(actual.get(key) != proof[key] for key in ("sha256", "git_blob_sha1", "origin")):
                raise ValueError(f"approved MIT notice missing or changed: {package}/{name}")
    elif review["status"] == "apache_2_redistribution":
        actual = notices.get("LICENSE-APACHE-2.0.txt", {})
        if any(actual.get(key) != review["notice"][key] for key in ("git_blob_sha1", "origin")):
            raise ValueError(f"approved Apache notice missing or changed: {package}")


def render_notices(report):
    text = [
        "# Kvalah Workspace · third-party notices", "",
        "Dependency declarations and supplied notices for this locked build.", "",
        "| Package | License declaration | Notice files | Attribution review |",
        "| --- | --- | --- | --- |",
    ]
    for key, entry in sorted(report["packages"].items()):
        filenames = ", ".join(sorted(entry["notices"])) or "upstream text pending"
        review = entry.get("locked_crate_review", {})
        status = "attribution pending" if review.get("status") == "blocked_attribution" else (
            entry.get("distribution_license") or "—"
        )
        text.append(f"| {key} | {entry['license'] or 'unresolved'} | {filenames} | {status} |")
    text.extend([
        "", "The license-terms directory contains reference text from SPDX.",
        "Reference texts do not replace missing package-specific notices or attribution.",
        "The WebView2 Runtime and WKWebView are supplied by their respective platform vendors.",
    ])
    if "native_sdk_evidence" in report:
        text.extend([
            "Windows includes the statically linked WebView2 1.0.3650.58 x64 loader.",
            "The Microsoft.Web.WebView2-1.0.3650.58 directory contains the matching SDK license and notices.",
        ])
    return "\n".join(text) + "\n"
