from pathlib import Path
from unittest.mock import patch
import hashlib
import importlib.util
import io
import json
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
from workspace_notice_manifest import (
    LEGACY_NOTICE_SCHEMA, NOTICE_SCHEMA, apply_mit_review, git_blob, missing_notice_text, render_notices,
)

spec = importlib.util.spec_from_file_location("workspace_package_audit", SCRIPTS / "audit-native-workspace-package.py")
auditor = importlib.util.module_from_spec(spec)
spec.loader.exec_module(auditor)
spec = importlib.util.spec_from_file_location("workspace_notice_collector", SCRIPTS / "collect-native-workspace-notices.py")
collector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(collector)


class LockedCrateNotices(unittest.TestCase):
    def setUp(self):
        scope = tempfile.TemporaryDirectory()
        self.addCleanup(scope.cleanup)
        root = Path(scope.name)
        self.registry = root / "src" / "index"
        cache = root / "cache" / "index"
        cache.mkdir(parents=True)
        self.package_id = "sample-1.0.0"
        self.archive = cache / f"{self.package_id}.crate"
        self.original = b"fixture published license and copyright"
        files = {
            "Cargo.toml": b'[package]\nname="sample"\nversion="1.0.0"\nlicense="MIT"\n',
            "LICENCE.txt": self.original,
            "COPYRIGHT": b"fixture original attribution",
        }
        unpacked = self.registry / self.package_id
        unpacked.mkdir(parents=True)
        (unpacked / "LICENCE.txt").write_bytes(b"altered extracted cache file")
        with tarfile.open(self.archive, "w:gz") as archive:
            for path, data in files.items():
                member = tarfile.TarInfo(f"{self.package_id}/{path}")
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        self.digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()

    def test_reads_original_licence_and_copyright_from_locked_archive(self):
        package, notices, vcs = collector.locked_crate_inputs(self.registry, self.package_id, {self.digest})
        self.assertEqual(package["license"], "MIT")
        self.assertEqual(notices, {"LICENCE.txt": self.original, "COPYRIGHT": b"fixture original attribution"})
        self.assertIsNone(vcs)

    def test_rejects_replaced_crate_archive(self):
        self.archive.write_bytes(b"substituted archive")
        with self.assertRaisesRegex(ValueError, "locked crate archive bytes changed"):
            collector.locked_crate_inputs(self.registry, self.package_id, {self.digest})


class PackageAudit(unittest.TestCase):
    def setUp(self):
        scope = tempfile.TemporaryDirectory()
        self.addCleanup(scope.cleanup)
        self.root = Path(scope.name)
        self.zip = self.root / "candidate.zip"
        self.report = self.root / "audit.json"
        self.files = {
            "LICENSE": b"fixture application terms",
            "historical-licenses/kvalah/LICENSE-MIT": b"fixture historical terms",
            "Kvalah.exe": b"fixture UI",
            "kvalah-desktop.exe": b"fixture service",
            "third-party/sample-1.0.0/LICENSE": b"fixture dependency terms",
            "third-party/THIRD_PARTY_NOTICES.md": b"fixture notices manifest",
        }

    @staticmethod
    def sha(content):
        return hashlib.sha256(content).hexdigest()

    def fixture(self, *, incomplete=False, corrupt=False, extra=None,
                sdk=True, sbom_extra=None, target="win-x64", execute=True, modern=False,
                review=None, declared_license="MIT", stale_summary=False,
                component_version="1.0.0", copyright_text=None, source_sha256=None, current=False,
                missing_spdx=False, tampered_spdx=False, scoped_notice=None, declared_inventory="MIT"):
        package_id = f"sample-{component_version}"
        notice = f"third-party/{package_id}/LICENSE"
        files = {name.replace("sample-1.0.0/", f"{package_id}/"): value for name, value in self.files.items()}
        expected = {} if incomplete else {"LICENSE": {"sha256": self.sha(files[notice])}}
        if copyright_text is not None:
            files[f"third-party/{package_id}/COPYRIGHT"] = copyright_text
            expected["COPYRIGHT"] = {"sha256": self.sha(copyright_text)}
        inventory = {
            "packages": {package_id: {"notices": expected}},
            "missing_notice_text": [package_id] if incomplete else [],
            "license_text_references": {},
        }
        components = [
            {"name": "sample", "version": component_version, "purl": f"pkg:cargo/sample@{component_version}"},
        ]
        if target == "win-x64":
            reference = (Path(__file__).resolve().parents[2] /
                "packaging/third-party/workspace-notices/Microsoft.Web.WebView2-1.0.3650.58")
            proof = json.loads((reference / "SDK-PROVENANCE.json").read_text(encoding="utf-8"))
            version = proof["version"]
            components.append({
                "name": "Microsoft.Web.WebView2", "version": version,
                "purl": f"pkg:nuget/Microsoft.Web.WebView2@{version}",
                "hashes": [{"alg": "SHA-256", "content": proof["local_static_lib_sha256"]}],
            })
            if sdk:
                for name in ("SDK-PROVENANCE.json", "LICENSE.txt", "NOTICE.txt"):
                    files[f"third-party/Microsoft.Web.WebView2-{version}/{name}"] = (reference / name).read_bytes()
                inventory["native_sdk_evidence"] = {"Microsoft.Web.WebView2": {
                    "version": version, "notices": proof["notices"],
                    "local_library_sha256": proof["local_static_lib_sha256"],
                }}
        if sbom_extra:
            components.append(sbom_extra)
        if modern or current:
            inventory["schema"] = NOTICE_SCHEMA if current else LEGACY_NOTICE_SCHEMA
            entry = inventory["packages"][package_id]
            entry["license"] = declared_inventory
            components[0]["licenses"] = [{"expression": declared_license}]
            if target == "win-x64":
                components[1]["licenses"] = [{"expression": "BSD-3-Clause"}]
            if review:
                entry["locked_crate_review"] = review
                if review["status"] == "mit_redistribution":
                    entry["distribution_license"] = "MIT"
                    components[0]["properties"] = [{"name": "kvalah:distribution-license", "value": "MIT"}]
                    if expected:
                        expected["LICENSE"].update({
                            "git_blob_sha1": git_blob(files[notice]),
                            "origin": "synthetic fixture source",
                        })
                if review["status"] == "mit_review_required":
                    components[0]["properties"] = [{"name": "kvalah:license-status", "value": "REVIEW_REQUIRED"}]
                    if scoped_notice is not None:
                        name, proof = next(iter(review["scoped_notices"].items()))
                        files[f"third-party/{package_id}/{name}"] = scoped_notice
                        expected[name] = {
                            "sha256": self.sha(scoped_notice), "git_blob_sha1": git_blob(scoped_notice),
                            "origin": proof["origin"], "scope": proof["scope"],
                        }
            if current:
                terms = auditor.NOTICE_SOURCES.parent / "license-terms"
                upstream = Path(__file__).resolve().parents[2] / "packaging/third-party/workspace-notices/license-terms"
                references = json.loads((terms / "LICENSE-TERMS.json").read_text(encoding="utf-8"))
                for name, reference in references.items():
                    if name == "MIT.txt" and missing_spdx:
                        continue
                    data = (upstream / name).read_bytes()
                    if name == "MIT.txt" and tampered_spdx:
                        data += b"tampered"
                        reference["git_blob_sha1"] = git_blob(data)
                    files[f"third-party/license-terms/{name}"] = data
                    inventory["license_text_references"][name] = {**reference, "sha256": self.sha(data)}
                inventory["missing_notice_text"] = missing_notice_text(inventory["packages"])
            if not stale_summary:
                files["third-party/THIRD_PARTY_NOTICES.md"] = render_notices(inventory).encode()
        files["third-party/dependencies.json"] = json.dumps(inventory).encode()
        files["third-party/SBOM.cdx.json"] = json.dumps({
            "bomFormat": "CycloneDX", "components": components,
        }).encode()
        if incomplete:
            del files[notice]
        if corrupt:
            files[notice] = b"invalid notice bytes"
        files["BUILD-MANIFEST.json"] = json.dumps({
            "candidate_commit": "a" * 40, "candidate_tree": "b" * 40,
            "signature": "unsigned_candidate", "build": 21 if current else 19 if modern else 13, "version": "0.10.0",
            "source_archive": "synthetic.tar.gz", "source_sha256": source_sha256 or "c" * 64,
            "license_sha256": self.sha(files["LICENSE"]),
            "files": {name: self.sha(content) for name, content in files.items()},
        }).encode()
        if target == "mac-arm64":
            prefix = "Kvalah Workspace.app/Contents/"
            executables = {
                prefix + "MacOS/Kvalah": files.pop("Kvalah.exe"),
                prefix + "MacOS/kvalah-desktop": files.pop("kvalah-desktop.exe"),
            }
            files["build-source.json"] = files.pop("BUILD-MANIFEST.json")
            files = {prefix + "Resources/" + name: content for name, content in files.items()}
            files.update(executables)
        else:
            executables = {}
        if extra:
            files[extra] = b"unexpected"
        with zipfile.ZipFile(self.zip, "w") as archive:
            for name, content in files.items():
                entry = zipfile.ZipInfo(name)
                entry.create_system = 3
                mode = 0o755 if execute and name in executables else 0o644
                entry.external_attr = (stat.S_IFREG | mode) << 16
                archive.writestr(entry, content)

    def verify(self, *args, target="win-x64"):
        self.report.unlink(missing_ok=True)
        verifier = Path(__file__).resolve().parents[1] / "audit-native-workspace-package.py"
        return subprocess.run([
            sys.executable, str(verifier), str(self.zip), "--target", target,
            "--report", str(self.report), *args,
        ], check=False, capture_output=True, text=True)

    def test_exact_bytes_and_complete_license_inventory(self):
        self.fixture()
        result = self.verify("--require-complete", "--expected-sha256", self.sha(self.zip.read_bytes()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.report.read_text())["notices"]["notice_files_verified"], 3)

    def test_rejects_mismatched_target_sdk_or_component_inventory(self):
        for extra in (
            {"name": "added", "version": "1.0.0", "purl": "pkg:cargo/added@1.0.0"},
            {"name": "sample", "version": "1.0.0", "purl": "pkg:cargo/sample@1.0.0"},
        ):
            with self.subTest(extra=extra):
                self.fixture(sbom_extra=extra)
                self.assertEqual(self.verify("--require-complete").returncode, 2)
        self.fixture(sdk=False)
        self.assertIn("WebView2 SDK inventory", self.verify("--require-complete").stderr)

    def test_macos_package_keeps_executable_modes(self):
        self.fixture(target="mac-arm64", execute=False)
        result = self.verify("--require-complete", target="mac-arm64")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("missing Mach-O execute permissions", result.stderr)
        self.fixture(target="mac-arm64")
        result = self.verify("--require-complete", target="mac-arm64")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_checks_approved_source_revision_and_tree(self):
        self.fixture()
        result = self.verify("--expected-commit", "a" * 40, "--expected-tree", "d" * 40)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("Approved source revision does not match", result.stderr)

    def test_incomplete_notice_inventory_blocks_signing(self):
        self.fixture(incomplete=True)
        result = self.verify("--require-complete")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("REVIEW_REQUIRED", result.stderr)

    def test_detects_tampered_notice_and_archive_sha(self):
        self.fixture(corrupt=True)
        result = self.verify()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("package notice missing or changed", result.stderr)
        self.assertEqual(self.verify("--expected-sha256", "d" * 64).returncode, 2)

    def test_rejects_case_collision_and_directory_traversal(self):
        for relative in ("kVALAH.exe", "../outside"):
            with self.subTest(relative=relative):
                self.fixture(extra=relative)
                self.assertEqual(self.verify().returncode, 2)

    def test_modern_requires_matching_notices_and_sbom(self):
        for target in ("win-x64", "mac-arm64"):
            with self.subTest(target=target):
                self.fixture(target=target, modern=True, stale_summary=True)
                self.assertIn("THIRD_PARTY_NOTICES does not describe", self.verify(target=target).stderr)
                self.fixture(target=target, modern=True)
                self.assertIn("reviewed dependency missing", self.verify(target=target).stderr)

    def test_modern_approved_mit_is_bound_to_reviewed_bytes_and_target(self):
        target = "mac-arm64"
        raw = self.files["third-party/sample-1.0.0/LICENSE"]
        review = {"status": "mit_redistribution", "declared_license": "MIT", "targets": [target],
                  "verified_mit_notices": {"LICENSE": {
                      "sha256": self.sha(raw), "git_blob_sha1": git_blob(raw), "origin": "synthetic fixture source",
                  }}}
        source = self.root / "notice-review.json"
        source.write_text(json.dumps({"_locked_crate_reviews": {"sample-1.0.0": review}}), encoding="utf-8")
        with patch.object(auditor, "NOTICE_SOURCES", source):
            self.fixture(target=target, modern=True, review=review)
            status = auditor.audit(self.zip, target)["notices"]
            self.assertEqual(status["missing_notice_text"], [])
            self.assertEqual(status["legacy_unresolved_attribution"], [])
            self.fixture(target=target, modern=True, review=review, declared_license="Apache-2.0")
            with self.assertRaisesRegex(ValueError, "SBOM license declaration differs"):
                auditor.audit(self.zip, target)
            self.files["third-party/sample-1.0.0/LICENSE"] = b"unrelated replacement"
            self.fixture(target=target, modern=True, review=review)
            with self.assertRaisesRegex(ValueError, "applicable notice missing or changed"):
                auditor.audit(self.zip, target)

    def test_candidate_with_attribution_gap_stays_blocked_when_a_notice_is_present(self):
        review = {"status": "blocked_attribution", "declared_license": "MIT", "targets": ["mac-arm64"]}
        source = self.root / "notice-review.json"
        source.write_text(json.dumps({"_locked_crate_reviews": {"sample-1.0.0": review}}), encoding="utf-8")
        self.fixture(target="mac-arm64", modern=True, review=review)
        with patch.object(auditor, "NOTICE_SOURCES", source):
            result = auditor.audit(self.zip, "mac-arm64")["notices"]
        self.assertEqual(result["missing_notice_text"], [])
        self.assertEqual(result["legacy_unresolved_attribution"], ["sample-1.0.0"])

    def test_independent_reference_rejects_consistent_notice_inventory_changes(self):
        target = "mac-arm64"
        reference = self.root / "empty-review.json"
        reference.write_text("{}", encoding="utf-8")
        notice_dir = self.root / "approved"
        prefix = "Kvalah Workspace.app/Contents/Resources/third-party/"
        self.fixture(target=target, modern=True, copyright_text=b"fixture original attribution")
        with zipfile.ZipFile(self.zip) as archive:
            for name in archive.namelist():
                if name.startswith(prefix):
                    destination = notice_dir / name.removeprefix(prefix)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    destination.write_bytes(archive.read(name))
        with patch.object(auditor, "NOTICE_SOURCES", reference):
            self.assertEqual(auditor.audit(self.zip, target, approved_notices=notice_dir)["notices"]["missing_notice_text"], [])
            for name, fields in (
                ("removed copyright", {}),
                ("unapproved copyright", {"copyright_text": b"fixture substituted attribution"}),
                ("wrong dependency version", {"component_version": "1.2.0", "copyright_text": b"fixture original attribution"}),
            ):
                with self.subTest(name=name):
                    self.fixture(target=target, modern=True, **fields)
                    with self.assertRaisesRegex(ValueError, "differ from the approved notice directory"):
                        auditor.audit(self.zip, target, approved_notices=notice_dir)

    def test_rejects_untracked_notice_file_in_modern_package(self):
        target = "mac-arm64"
        reference = self.root / "empty-review.json"
        reference.write_text("{}", encoding="utf-8")
        self.fixture(target=target, modern=True,
                     extra="Kvalah Workspace.app/Contents/Resources/third-party/sample-1.0.0/COPYRIGHT")
        with patch.object(auditor, "NOTICE_SOURCES", reference):
            with self.assertRaisesRegex(ValueError, "untracked or missing files"):
                auditor.audit(self.zip, target)

    def test_checks_independent_source_archive_bytes(self):
        source = self.root / "synthetic.tar.gz"
        source.write_bytes(b"fixture approved source archive")
        self.fixture(source_sha256=self.sha(source.read_bytes()))
        result = self.verify("--source-archive", str(source), "--require-complete")
        self.assertEqual(result.returncode, 0, result.stderr)
        source.write_bytes(b"different source archive")
        result = self.verify("--source-archive", str(source), "--require-complete")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("Source archive SHA-256 does not match", result.stderr)


    def current_review(self):
        target = "mac-arm64"
        package = "sample-1.0.0"
        self.original_scoped_notice = b"fixture original copyright and permission"
        self.notice_policy = self.root / "notice-review.json"
        legacy = {"status": "blocked_attribution", "declared_license": "MIT", "targets": [target],
                  "crate_sha256": "e" * 64}
        policy = {"open_questions": ["Fixture review question"], "scoped_notices": {"COPYRIGHT": {
            "sha256": self.sha(self.original_scoped_notice), "git_blob_sha1": git_blob(self.original_scoped_notice),
            "origin": "synthetic origin", "scope": "fixture scope", "source_path": "fixtures/COPYRIGHT",
        }}}
        self.notice_policy.write_text(json.dumps({
            "_locked_crate_reviews": {package: legacy}, "_mit_review_policies": {package: policy},
        }), encoding="utf-8")
        upstream = auditor.NOTICE_SOURCES.parent / "license-terms/LICENSE-TERMS.json"
        terms = self.root / "license-terms"
        terms.mkdir()
        (terms / upstream.name).write_bytes(upstream.read_bytes())
        return apply_mit_review(legacy, policy)

    def verify_current(self, *args):
        self.report.unlink(missing_ok=True)
        command = ["audit", str(self.zip), "--target", "mac-arm64", "--report", str(self.report), *args]
        with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy), patch.object(sys, "argv", command):
            with patch.object(sys, "stderr", io.StringIO()):
                try:
                    auditor.main()
                except SystemExit as result:
                    code = result.code
                else:
                    code = 0
        return code, json.loads(self.report.read_text(encoding="utf-8"))

    def test_scoped_attribution_gap_allows_technical_only(self):
        review = self.current_review()
        with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy):
            self.fixture(target="mac-arm64", current=True, review=review, incomplete=True,
                         scoped_notice=self.original_scoped_notice)
        for option, expected in (("technical-package", 0), ("public-distribution", 3)):
            with self.subTest(gate=option):
                code, report = self.verify_current("--gate", option)
                self.assertEqual(code, expected)
                self.assertEqual(report["status"], "REVIEW_REQUIRED")
                self.assertEqual(report["gates"], {"TECHNICAL_PACKAGE_GATE": "PASS", "PUBLIC_DISTRIBUTION_GATE": "BLOCKED"})
                component = report["notices"]["review_required"]["sample-1.0.0"]
                self.assertEqual(component["declared_terms"]["license"], "MIT")
                self.assertEqual(component["known_obligations"]["retained_notices"], ["COPYRIGHT"])
                self.assertEqual(component["evidence"]["open_questions"], ["Fixture review question"])
        self.assertEqual(self.verify_current("--require-complete")[0], 3)

    def test_v3_missing_or_substituted_mandatory_text_blocks_both_gates(self):
        review = self.current_review()
        for change in (
            {"scoped_notice": None},
            {"scoped_notice": b"not original", "incomplete": True},
            {"scoped_notice": self.original_scoped_notice, "missing_spdx": True},
            {"scoped_notice": self.original_scoped_notice, "tampered_spdx": True},
            {"scoped_notice": self.original_scoped_notice, "declared_license": "Apache-2.0",
             "declared_inventory": "Apache-2.0"},
        ):
            with self.subTest(change=change):
                with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy):
                    self.fixture(target="mac-arm64", current=True, review=review, **change)
                for gate in ("technical-package", "public-distribution"):
                    code, report = self.verify_current("--gate", gate)
                    self.assertEqual(code, 4)
                    self.assertEqual(report["status"], "NON_COMPLIANT")
                    self.assertEqual(set(report["gates"].values()), {"FAIL"})

    def test_v3_bad_zip_digest_is_integrity_failure(self):
        review = self.current_review()
        with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy):
            self.fixture(target="mac-arm64", current=True, review=review, scoped_notice=self.original_scoped_notice)
        code, report = self.verify_current("--gate", "technical-package", "--expected-sha256", "9" * 64)
        self.assertEqual(code, 2)
        self.assertEqual(report["status"], "INTEGRITY_FAILURE")
        self.assertEqual(set(report["gates"].values()), {"FAIL"})

    def test_public_decision_is_external_pinned_and_bound_to_candidate_and_scope(self):
        review = self.current_review()
        with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy):
            self.fixture(target="mac-arm64", current=True, review=review, scoped_notice=self.original_scoped_notice)
        document = self.root / "synthetic-approval.json"
        approval = {
            "schema": "kvalah-workspace-public-decision/1", "decision": "approve-public-distribution",
            "owner": "Fixture owner", "assessment_reference": "Fixture legal assessment",
            "archive_sha256": self.sha(self.zip.read_bytes()), "target": "mac-arm64",
            "candidate_commit": "a" * 40, "candidate_tree": "b" * 40, "reviewed_packages": ["sample-1.0.0"],
        }
        options = ("--gate", "public-distribution", "--public-decision", str(document))
        for update, expected in (({}, 0), ({"reviewed_packages": []}, 2),
                                 ({"archive_sha256": "9" * 64}, 2), ({"owner": " "}, 2)):
            with self.subTest(update=update):
                raw = json.dumps({**approval, **update}).encode()
                document.write_bytes(raw)
                code, report = self.verify_current(*options, "--expected-decision-sha256", self.sha(raw))
                self.assertEqual(code, expected)
                if expected == 0:
                    self.assertEqual(report["status"], "REVIEW_REQUIRED")
                    self.assertEqual(report["gates"]["PUBLIC_DISTRIBUTION_GATE"], "PASS")
        self.assertEqual(self.verify_current(*options, "--expected-decision-sha256", "9" * 64)[0], 2)
        with patch.object(auditor, "NOTICE_SOURCES", self.notice_policy):
            self.fixture(target="mac-arm64", current=True, review=review, missing_spdx=True,
                         scoped_notice=self.original_scoped_notice)
        self.assertEqual(self.verify_current(*options, "--expected-decision-sha256", self.sha(document.read_bytes()))[0], 4)
