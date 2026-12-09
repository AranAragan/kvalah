from pathlib import Path
import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
import zipfile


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
        }

    @staticmethod
    def sha(content):
        return hashlib.sha256(content).hexdigest()

    def fixture(self, *, incomplete=False, corrupt=False, extra=None):
        notice = "third-party/sample-1.0.0/LICENSE"
        files = self.files.copy()
        expected = {} if incomplete else {"LICENSE": {"sha256": self.sha(files[notice])}}
        files["third-party/dependencies.json"] = json.dumps({
            "packages": {"sample-1.0.0": {"notices": expected}},
            "missing_notice_text": ["sample-1.0.0"] if incomplete else [],
            "license_text_references": {},
        }).encode()
        files["third-party/SBOM.cdx.json"] = json.dumps({"components": [
            {"name": "sample", "version": "1.0.0", "purl": "pkg:cargo/sample@1.0.0"},
        ]}).encode()
        if incomplete:
            del files[notice]
        if corrupt:
            files[notice] = b"invalid notice bytes"
        files["BUILD-MANIFEST.json"] = json.dumps({
            "candidate_commit": "a" * 40, "candidate_tree": "b" * 40,
            "signature": "unsigned_candidate", "build": 13, "version": "0.10.0",
            "source_archive": "synthetic.tar.gz", "source_sha256": "c" * 64,
            "license_sha256": self.sha(files["LICENSE"]),
            "files": {name: self.sha(content) for name, content in files.items()},
        }).encode()
        if extra:
            files[extra] = b"unexpected"
        with zipfile.ZipFile(self.zip, "w") as archive:
            for name, content in files.items():
                archive.writestr(name, content)

    def verify(self, *args):
        verifier = Path(__file__).resolve().parents[1] / "audit-native-workspace-package.py"
        return subprocess.run([
            sys.executable, str(verifier), str(self.zip), "--target", "win-x64",
            "--report", str(self.report), *args,
        ], check=False, capture_output=True, text=True)

    def test_exact_bytes_and_complete_license_inventory(self):
        self.fixture()
        result = self.verify("--require-complete", "--expected-sha256", self.sha(self.zip.read_bytes()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.report.read_text())["notices"]["notice_files_verified"], 1)

    def test_incomplete_notice_inventory_blocks_signing(self):
        self.fixture(incomplete=True)
        result = self.verify("--require-complete")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("BLOCKED_NOTICE_PROVENANCE", result.stderr)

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
