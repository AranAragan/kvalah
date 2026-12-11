"""Shared serialization and review rules for the Workspace notice inventory."""

import hashlib


LEGACY_NOTICE_SCHEMA = "kvalah-workspace-notices/2"
NOTICE_SCHEMA = "kvalah-workspace-notices/3"
MIT_PERMISSION_REFERENCE = "MIT.txt"


class LicenseViolation(ValueError):
    """A pinned, applicable license obligation is demonstrably unmet."""


def apply_mit_review(review, policy):
    if policy is None:
        return review
    if not review or (review["status"], review["declared_license"]) != ("blocked_attribution", "MIT"):
        raise ValueError("MIT evidence policy requires an independently reviewed MIT declaration")
    if not policy["open_questions"]:
        raise ValueError("MIT evidence policy requires a documented open question")
    return {
        **review, "status": "mit_review_required",
        "permission_reference": MIT_PERMISSION_REFERENCE,
        "open_questions": policy["open_questions"],
        "scoped_notices": policy.get("scoped_notices", {}),
    }


def git_blob(raw):
    return hashlib.sha1(f"blob {len(raw)}\0".encode() + raw).hexdigest()


def distribution_license(review, license_id, package):
    if review is None:
        return None
    if review["declared_license"] != license_id:
        raise LicenseViolation(f"reviewed license declaration changed: {package}")
    match review["status"]:
        case "blocked_attribution" | "mit_review_required":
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
    for name, proof in required_notice_proofs(review, {}).items():
        actual = notices.get(name, {})
        if any(actual.get(key) != value for key, value in proof.items()):
            raise LicenseViolation(f"applicable notice missing or changed: {package}/{name}")


def required_notice_proofs(review, supplemental):
    proofs = {
        name: {key: proof[key] for key in ("origin", "git_blob_sha1")}
        for name, proof in supplemental.items()
    }
    if review:
        if review["status"] == "apache_2_redistribution":
            notice = review["notice"]
            proofs["LICENSE-APACHE-2.0.txt"] = {key: notice[key] for key in ("origin", "git_blob_sha1")}
        for name, proof in review.get("verified_mit_notices", {}).items():
            proofs[name] = {key: proof[key] for key in ("origin", "git_blob_sha1", "sha256")}
        for name, proof in review.get("scoped_notices", {}).items():
            proofs[name] = {key: proof[key] for key in ("origin", "git_blob_sha1", "sha256", "scope")}
    return proofs


def missing_notice_text(packages):
    return sorted(
        name for name, record in packages.items()
        if not record["notices"] and record.get("locked_crate_review", {}).get("status") != "mit_review_required"
    )


def render_notices(report):
    text = [
        "# Kvalah Workspace · third-party notices", "",
        "Dependency declarations and supplied notices for this locked build.", "",
        "| Package | License declaration | Notice files | Attribution review |",
        "| --- | --- | --- | --- |",
    ]
    reviews = {}
    for key, entry in sorted(report["packages"].items()):
        filenames = ", ".join(sorted(entry["notices"])) or "upstream text pending"
        review = entry.get("locked_crate_review", {})
        status = "attribution pending" if review.get("status") == "blocked_attribution" else (
            entry.get("distribution_license") or "—"
        )
        if review.get("status") == "mit_review_required":
            reference = review["permission_reference"]
            files = [f"[{reference}](license-terms/{reference})"]
            files.extend(f"[{name}]({key}/{name})" for name in sorted(entry["notices"]))
            filenames = ", ".join(files)
            status = "REVIEW_REQUIRED"
            reviews[key] = review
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
    if reviews:
        text.extend([
            "", "## Kvalah editorial notes on evidence", "",
            "The linked MIT reference supplies the standard permission and disclaimer text. Its copyright placeholder",
            "is part of the SPDX template. Verbatim upstream notices with verified scope are linked separately.",
            "REVIEW_REQUIRED records open attribution or provenance questions for public distribution.",
        ])
        for key, review in reviews.items():
            text.extend(["", f"### {key}", ""])
            text.extend(f"- {question}" for question in review["open_questions"])
            text.extend(f"- {name}. {proof['scope']}" for name, proof in sorted(review["scoped_notices"].items()))
    return "\n".join(text) + "\n"
